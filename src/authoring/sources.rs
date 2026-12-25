//! Source resolution + artifact I/O. Turns a declared source into a wire
//! `ModEntry` / `AssetEntry` (Modrinth lookup or local cache read), and holds
//! the cache/static read-write-URL helpers the build and bootstrap passes
//! share. Internal to the authoring layer.

use super::curseforge::{CurseForge, FileInfo};
use super::modrinth::{Modrinth, Version as MrVersion};
use crate::domain::{AssetEntry, DeclaredAsset, DeclaredMod, ModEntry, Source, SourceDecl};
use crate::registry::{Registry, queries};
use crate::storage::{cache_jar_path_in, is_safe_rel_path, sha1_shard};
use anyhow::{Context, Result, anyhow, bail};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Per-process temp-file sequence so concurrent writers to the same target use
/// distinct temp files instead of colliding on one shared `.tmp`.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(super) struct ModrinthCache {
    inner: tokio::sync::Mutex<HashMap<(String, String), MrVersion>>,
}

impl ModrinthCache {
    pub(super) async fn get_or_fetch(
        &self,
        modrinth: &Modrinth,
        project_id: &str,
        version_id: &str,
    ) -> Result<MrVersion> {
        let key = (project_id.to_string(), version_id.to_string());
        if let Some(v) = self.inner.lock().await.get(&key) {
            return Ok(v.clone());
        }
        let v = modrinth.project_version(project_id, version_id).await?;
        self.inner.lock().await.insert(key, v.clone());
        Ok(v)
    }

    /// Put a version in before anybody asks for it. Keyed by the project the
    /// version itself names, so a pin naming another project misses and is
    /// resolved on its own -- where the mismatch is reported rather than
    /// papered over.
    pub(super) async fn seed(&self, version: MrVersion) {
        self.inner
            .lock()
            .await
            .insert((version.project_id.clone(), version.id.clone()), version);
    }
}

/// The CurseForge half of the same idea: a pinned file, remembered for the
/// build that is resolving it.
#[derive(Default)]
pub(super) struct CurseForgeCache {
    inner: tokio::sync::Mutex<HashMap<(i64, i64), FileInfo>>,
}

impl CurseForgeCache {
    pub(super) async fn get_or_fetch(
        &self,
        cf: &CurseForge,
        project_id: i64,
        file_id: i64,
    ) -> Result<FileInfo> {
        if let Some(f) = self.inner.lock().await.get(&(project_id, file_id)) {
            return Ok(f.clone());
        }
        let f = cf.file(project_id, file_id).await?;
        self.inner
            .lock()
            .await
            .insert((project_id, file_id), f.clone());
        Ok(f)
    }

    /// Keyed by the project the answer itself names, so a pin whose project and
    /// file disagree misses and goes to [`CurseForge::file`], which is where
    /// that disagreement is caught.
    pub(super) async fn seed(&self, file: FileInfo) {
        self.inner
            .lock()
            .await
            .insert((file.project_id, file.file_id), file);
    }
}

/// The publishers a build may have to ask, in one parameter.
///
/// Grouped rather than passed loose because they belong together: a pin names
/// one of them, and a build that cannot reach the one it names has to say which
/// it was. `curseforge` is absent when the mirror holds no key.
pub(super) struct Upstream<'a> {
    pub modrinth: &'a Modrinth,
    pub modrinth_cache: &'a ModrinthCache,
    pub curseforge: Option<&'a CurseForge>,
    pub curseforge_cache: &'a CurseForgeCache,
}

pub(super) async fn resolve_mod(
    decl: &DeclaredMod,
    storage: &Path,
    mirror_base: &str,
    up: &Upstream<'_>,
    registry: &Arc<Registry>,
    fell_back: &mut Vec<String>,
) -> Result<ModEntry> {
    // filename lands in the manifest and the launcher writes mods/<filename>.
    // Reject traversal (any '/', '\\', leading dot, or empty) but keep the broad
    // jar-name charset -- real mod filenames carry brackets, spaces, plus, etc.
    if decl.filename.is_empty()
        || decl.filename.starts_with('.')
        || decl.filename.contains('/')
        || decl.filename.contains('\\')
    {
        bail!("mod filename {:?} is not a safe filename", decl.filename);
    }
    let (sha1, size_bytes, source) = match &decl.source {
        SourceDecl::Modrinth {
            project_id,
            version_id,
        } => {
            // The network is asked first: it is authoritative, and a version
            // re-uploaded upstream must not be built from stale numbers. Only
            // when it cannot answer does the registry stand in -- with what the
            // harvest recorded for this exact version id, which is the same file
            // the build would have downloaded. A pack that has been built before
            // therefore keeps building through an outage (#57); one naming a
            // version the mirror has never seen still fails, and says so.
            match up
                .modrinth_cache
                .get_or_fetch(up.modrinth, project_id, version_id)
                .await
            {
                Ok(v) => {
                    let f = v.primary_file().ok_or_else(|| {
                        anyhow!(
                            "Modrinth version {project_id}/{version_id} ships no file -- \
                             upstream published the version without a jar; pin another one"
                        )
                    })?;
                    (
                        f.hashes.sha1.clone(),
                        f.size,
                        Source::Modrinth {
                            project_id: project_id.clone(),
                            version_id: version_id.clone(),
                        },
                    )
                }
                Err(upstream) => {
                    let known = {
                        let vid = version_id.clone();
                        registry
                            .read(move |c| queries::modrinth_file_by_version_id(c, &vid))
                            .await
                            .unwrap_or(None)
                    };
                    let Some((sha1, size)) = known else {
                        return Err(upstream).with_context(|| {
                            format!(
                                "resolving Modrinth mod {} -- and the registry has no record of \
                                 version {version_id}, so there is nothing to build it from",
                                decl.filename
                            )
                        });
                    };
                    fell_back.push(decl.filename.clone());
                    (
                        sha1,
                        size,
                        Source::Modrinth {
                            project_id: project_id.clone(),
                            version_id: version_id.clone(),
                        },
                    )
                }
            }
        }
        SourceDecl::CurseForge {
            project_id,
            file_id,
        } => {
            let Some(cf) = up.curseforge else {
                bail!(
                    "mod {} is pinned to CurseForge file {project_id}/{file_id}, and this mirror \
                     has no CurseForge key configured, so it cannot resolve one. Set \
                     SMRT_CURSEFORGE_API_KEY, or pin the file from the mirror's own cache.",
                    decl.filename
                );
            };
            let info = up
                .curseforge_cache
                .get_or_fetch(cf, *project_id, *file_id)
                .await
                .with_context(|| format!("resolving CurseForge mod {}", decl.filename))?;

            // No sha1 means the launcher would have nothing to verify the
            // download against, which is the one thing the manifest is for.
            let Some(sha1) = info.sha1 else {
                bail!(
                    "CurseForge publishes no sha1 for {}/{} ({}), so a manifest entry for mod {} \
                     could not be verified after download",
                    project_id,
                    file_id,
                    info.display_name,
                    decl.filename
                );
            };

            // Distribution disabled: the file may be named and must not be
            // served. Naming it is only honest if the pack says whose it is and
            // where to get it, so the attribution is required rather than
            // encouraged -- a launcher has nothing else to send a player to.
            if info.download_url.is_none() {
                let display = decl.display.as_ref();
                let named = display
                    .and_then(|d| d.name.as_deref())
                    .is_some_and(|s| !s.trim().is_empty());
                let linked = display
                    .and_then(|d| d.url.as_deref())
                    .is_some_and(|s| !s.trim().is_empty());
                if !named || !linked {
                    bail!(
                        "the author of CurseForge project {project_id} does not allow third-party \
                         distribution, so mod {} cannot be served and must be named instead: give \
                         it display.name and display.url so a player is told whose file it is and \
                         where to get it",
                        decl.filename
                    );
                }
            }

            (
                sha1,
                info.size_bytes,
                Source::CurseForge {
                    project_id: *project_id,
                    file_id: *file_id,
                    url: info.download_url,
                },
            )
        }
        // A release asset is public and its URL is derivable, so the manifest
        // carries a link to the publisher and nothing is served from here. The
        // hash is the one thing GitHub does not publish, which is why this goes
        // through the registry rather than straight into a URL.
        SourceDecl::Github { repo, tag, asset } => {
            let got = super::github::resolve(repo, tag, asset, up.modrinth, registry)
                .await
                .with_context(|| format!("resolving GitHub mod {}", decl.filename))?;
            (
                got.sha1,
                got.size,
                Source::Github {
                    repo: repo.clone(),
                    tag: tag.clone(),
                    asset: asset.clone(),
                    url: got.url,
                },
            )
        }
        SourceDecl::SmrtCache { sha1 } => {
            let path = cache_jar_path(storage, sha1)?;
            let meta = tokio::fs::metadata(&path).await.with_context(|| {
                format!(
                    "cache jar {} not found for mod {}",
                    path.display(),
                    decl.filename
                )
            })?;
            (
                sha1.clone(),
                meta.len(),
                Source::SmrtCache {
                    url: cache_url(mirror_base, sha1),
                },
            )
        }
        SourceDecl::SmrtStatic { .. } => {
            bail!(
                "mod {} uses smrt_static source -- mods must be modrinth, curseforge or smrt_cache",
                decl.filename
            );
        }
    };

    Ok(ModEntry {
        filename: decl.filename.clone(),
        sha1,
        size_bytes,
        // required is derived from the dependency graph at build time (a mod another
        // present mod hard-depends on), never hand-set -- start it false here.
        required: false,
        default_enabled: decl.default_enabled,
        source,
        display: decl.display.clone(),
        slug: decl.slug.clone(),
        // settled by the build, from the pack's classification
        env: None,
    })
}

pub(super) async fn resolve_asset(
    decl: &DeclaredAsset,
    pack_id: &str,
    storage: &Path,
    mirror_base: &str,
    modrinth: &Modrinth,
    cache: &ModrinthCache,
) -> Result<AssetEntry> {
    // dest lands verbatim in the published manifest and a launcher places files
    // at it. Reject traversal here -- the single choke point every asset
    // (config-authored, curator extras, generated) funnels through at build.
    if !is_safe_rel_path(&decl.dest) {
        bail!("asset dest {:?} is not a safe relative path", decl.dest);
    }
    let (sha1, size_bytes, source) = match &decl.source {
        SourceDecl::Modrinth {
            project_id,
            version_id,
        } => {
            let v = cache
                .get_or_fetch(modrinth, project_id, version_id)
                .await
                .with_context(|| format!("resolving Modrinth asset {}", decl.dest))?;
            let f = v.primary_file().ok_or_else(|| {
                anyhow!(
                    "Modrinth version {project_id}/{version_id} ships no file -- \
                     upstream published the version without a jar; pin another one"
                )
            })?;
            (
                f.hashes.sha1.clone(),
                f.size,
                Source::Modrinth {
                    project_id: project_id.clone(),
                    version_id: version_id.clone(),
                },
            )
        }
        SourceDecl::CurseForge { .. } => {
            bail!(
                "asset {} uses a curseforge source -- assets must be modrinth or smrt_static",
                decl.dest
            );
        }
        SourceDecl::Github { .. } => {
            bail!(
                "asset {} uses a github source -- assets must be modrinth or smrt_static",
                decl.dest
            );
        }
        SourceDecl::SmrtStatic { rel_path } => {
            let path = static_asset_path(storage, pack_id, rel_path)?;
            let bytes = tokio::fs::read(&path).await.with_context(|| {
                format!(
                    "static asset {} not found for {}",
                    path.display(),
                    decl.dest
                )
            })?;
            let size = bytes.len() as u64;
            let sha = sha1_hex(&bytes);
            (
                sha,
                size,
                Source::SmrtStatic {
                    url: static_url(mirror_base, pack_id, rel_path),
                },
            )
        }
        SourceDecl::SmrtCache { .. } => {
            bail!(
                "asset {} uses smrt_cache source -- assets must be modrinth or smrt_static",
                decl.dest
            );
        }
    };

    Ok(AssetEntry {
        dest: decl.dest.clone(),
        sha1,
        size_bytes,
        required: false,
        source,
        display: decl.display.clone(),
    })
}

pub(super) fn write_to_cache(root: &Path, sha1: &str, bytes: &[u8]) -> Result<()> {
    let path = cache_jar_path_in(root, sha1).ok_or_else(|| anyhow!("invalid sha1: {sha1}"))?;
    if is_removed_sha1(root, sha1) {
        bail!("sha1 {sha1} is on the removed-list (takedown) and cannot be re-ingested");
    }
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).context("creating cache prefix dir")?;
    }
    let tmp = path.with_extension(format!(
        "jar.tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("writing cache jar tmp");
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("renaming cache jar");
    }
    Ok(())
}

/// Honor the takedown list on the ingest path too (storage::save_cache_jar does
/// this for direct uploads). removed.txt lives at the storage root.
fn is_removed_sha1(root: &Path, sha1: &str) -> bool {
    match fs::read_to_string(root.join("removed.txt")) {
        Ok(content) => content.lines().any(|line| line.trim() == sha1),
        Err(_) => false,
    }
}

pub(super) fn write_to_static(static_dir: &Path, rel_path: &str, bytes: &[u8]) -> Result<()> {
    // co-locate the traversal guard with the write so no caller can escape static/
    if !is_safe_rel_path(rel_path) {
        bail!("unsafe static rel_path: {rel_path}");
    }
    let path = static_dir.join(rel_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("creating static parent dir")?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("writing static tmp");
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("renaming static");
    }
    Ok(())
}

pub(super) fn cache_jar_path(storage: &Path, sha1: &str) -> Result<PathBuf> {
    cache_jar_path_in(storage, sha1).ok_or_else(|| anyhow!("invalid sha1: {sha1}"))
}

pub(super) fn static_asset_path(storage: &Path, pack_id: &str, rel_path: &str) -> Result<PathBuf> {
    // same guard as the HTTP/write layers, not a weaker bespoke check
    if !is_safe_rel_path(rel_path) {
        bail!("invalid static rel_path: {rel_path}");
    }
    Ok(storage
        .join("packs")
        .join(pack_id)
        .join("static")
        .join(rel_path))
}

pub(super) fn cache_url(base: &str, sha1: &str) -> String {
    // sha1 is hex-only by construction (verified upstream); no encoding
    // needed for path segments here. Same shard as the on-disk layout.
    let base = base.trim_end_matches('/');
    format!("{base}/v1/cache/{}/{sha1}.jar", sha1_shard(sha1))
}

pub(super) fn static_url(base: &str, pack_id: &str, rel_path: &str) -> String {
    // rel_path may contain spaces, parens, plus, comma (storage's
    // validate_rel_path allows them since real resourcepack and
    // shaderpack filenames carry such characters). Manifest URLs are
    // consumed by strict HTTP clients (Java's URI, kotlinx ktor, Rust
    // reqwest) that reject raw spaces with HTTP 400 from nginx or
    // outright parse failures. Percent-encode every segment so the
    // published URL is RFC 3986-compliant; segment boundaries (/)
    // stay unencoded so the path structure survives.
    let base = base.trim_end_matches('/');
    let pack_enc = url_encode_segment(pack_id);
    let rel_enc = rel_path
        .split('/')
        .map(url_encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("{base}/v1/packs/{pack_enc}/static/{rel_enc}")
}

/// Percent-encode a single path segment using the RFC 3986 unreserved
/// set plus sub-delims, minus the path-structural ones. Equivalent in
/// scope to JavaScript's `encodeURIComponent` -- safe to drop into any
/// URL position that holds a single segment.
fn url_encode_segment(s: &str) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    // RFC 3986: pchar = unreserved / pct-encoded / sub-delims / ":" / "@"
    // We additionally encode "/", "?", "#", "[", "]", "&", "=" (would
    // change URL meaning), space (must always encode), and "%" (would
    // collide with already-encoded sequences).
    const SET: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'<')
        .add(b'>')
        .add(b'?')
        .add(b'[')
        .add(b'\\')
        .add(b']')
        .add(b'^')
        .add(b'`')
        .add(b'{')
        .add(b'|')
        .add(b'}')
        .add(b'/')
        .add(b'&')
        .add(b'=')
        .add(b'+');
    utf8_percent_encode(s, SET).to_string()
}

pub(super) fn sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf_decl(
        project_id: i64,
        file_id: i64,
        display: Option<crate::domain::Display>,
    ) -> DeclaredMod {
        DeclaredMod {
            filename: "ffe.jar".into(),
            default_enabled: true,
            source: SourceDecl::CurseForge {
                project_id,
                file_id,
            },
            display,
            slug: None,
            pulled: false,
        }
    }

    async fn resolve_cf(
        decl: &DeclaredMod,
        cf: Option<&CurseForge>,
    ) -> Result<crate::domain::ModEntry> {
        let dir = tempfile::tempdir().unwrap();
        let r = Arc::new(Registry::open_in_memory().unwrap());
        let modrinth = Modrinth::with_base("http://127.0.0.1:1").unwrap();
        let mut fell_back = Vec::new();
        resolve_mod(
            decl,
            dir.path(),
            "https://mirror.example",
            &Upstream {
                modrinth: &modrinth,
                modrinth_cache: &ModrinthCache::default(),
                curseforge: cf,
                curseforge_cache: &CurseForgeCache::default(),
            },
            &r,
            &mut fell_back,
        )
        .await
    }

    fn cf_file_json(mod_id: i64, url: &str) -> String {
        format!(
            r#"{{"data":{{"id":7,"modId":{mod_id},"displayName":"FFEnchants 1.1.5",
               "fileName":"ffe-1.1.5.jar","fileLength":1234,"downloadUrl":{url},
               "hashes":[{{"value":"beef","algo":1}}]}}}}"#
        )
    }

    /// The pin is valid and the mirror simply cannot act on it, so the failure
    /// has to say which of the two is missing rather than reading as a bad pin.
    #[tokio::test]
    async fn a_curseforge_pin_on_a_mirror_with_no_key_says_what_is_missing() {
        let err = resolve_cf(&cf_decl(300585, 7, None), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("SMRT_CURSEFORGE_API_KEY"), "{err}");
    }

    /// Naming a file we may not serve is allowed; naming it without telling the
    /// player whose it is and where to get it is not, because the manifest is
    /// then the only thing standing between them and a mod that never arrives.
    #[tokio::test]
    async fn a_file_that_may_not_be_redistributed_has_to_be_attributed() {
        let base = super::super::curseforge::stub(vec![(
            "/v1/mods/300585/files/7".into(),
            cf_file_json(300585, "null"),
        )])
        .await;
        let cf = CurseForge::with_base(&base, "k".into()).unwrap();

        let err = resolve_cf(&cf_decl(300585, 7, None), Some(&cf))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("display.name"), "asks for the name: {err}");
        assert!(err.contains("display.url"), "and for the link: {err}");

        // a name with no link is still half an answer
        let half = crate::domain::Display {
            name: Some("FFEnchants".into()),
            ..Default::default()
        };
        assert!(
            resolve_cf(&cf_decl(300585, 7, Some(half)), Some(&cf))
                .await
                .is_err(),
            "a name without a link does not tell a player where to go"
        );

        let full = crate::domain::Display {
            name: Some("FFEnchants".into()),
            url: Some("https://www.curseforge.com/minecraft/mc-mods/ffe".into()),
            ..Default::default()
        };
        let entry = resolve_cf(&cf_decl(300585, 7, Some(full)), Some(&cf))
            .await
            .expect("attributed, so it may be named");
        assert_eq!(entry.sha1, "beef");
        match entry.source {
            Source::CurseForge {
                project_id,
                file_id,
                url,
            } => {
                assert_eq!((project_id, file_id), (300585, 7));
                assert!(url.is_none(), "named, and deliberately not served");
            }
            other => panic!("wrong source: {other:?}"),
        }
    }

    /// The ordinary case: the author allows it, so the manifest carries a link
    /// and the launcher needs no key of its own.
    #[tokio::test]
    async fn a_distributable_file_lands_in_the_manifest_with_its_url() {
        let base = super::super::curseforge::stub(vec![(
            "/v1/mods/51195/files/7".into(),
            cf_file_json(51195, r#""https://edge.forgecdn.net/x.jar""#),
        )])
        .await;
        let cf = CurseForge::with_base(&base, "k".into()).unwrap();
        let entry = resolve_cf(&cf_decl(51195, 7, None), Some(&cf))
            .await
            .expect("nothing to attribute when it may be served");
        assert_eq!(entry.size_bytes, 1234);
        match entry.source {
            Source::CurseForge { url, .. } => {
                assert_eq!(url.as_deref(), Some("https://edge.forgecdn.net/x.jar"));
            }
            other => panic!("wrong source: {other:?}"),
        }
    }

    // A build must not die because Modrinth is down. The harvest already recorded
    // the sha1 and size of every version the mirror has seen, so the registry can
    // answer for a pinned version the network cannot -- and the build says it did
    // (#57).
    #[tokio::test]
    async fn a_pinned_modrinth_mod_resolves_from_the_registry_when_upstream_is_down() {
        use crate::registry::upsert;
        const NOW: &str = "2026-07-28T00:00:00Z";
        let dir = tempfile::tempdir().unwrap();
        let r = Arc::new(Registry::open_in_memory().unwrap());
        r.with_conn_mut(|c| {
            let id = upsert::upsert_mod_by_alias(c, &[("modid", "jei")], NOW)?;
            upsert::upsert_mod_version(
                c,
                id,
                "4.16.1",
                &["forge"],
                &"a".repeat(40),
                4242,
                Some("jei.jar"),
                None,
                NOW,
            )?;
            upsert::set_mod_version_modrinth(c, &"a".repeat(40), Some("VERSION_ID"), NOW)?;
            Ok(())
        })
        .unwrap();

        // port 1 refuses instantly: an outage without the wait
        let modrinth = Modrinth::with_base("http://127.0.0.1:1").unwrap();
        let decl = DeclaredMod {
            filename: "jei.jar".into(),
            default_enabled: true,
            source: SourceDecl::Modrinth {
                project_id: "PROJ".into(),
                version_id: "VERSION_ID".into(),
            },
            display: None,
            slug: None,
            pulled: false,
        };
        let mut fell_back = Vec::new();
        let entry = resolve_mod(
            &decl,
            dir.path(),
            "https://mirror.example",
            &Upstream {
                modrinth: &modrinth,
                modrinth_cache: &ModrinthCache::default(),
                curseforge: None,
                curseforge_cache: &CurseForgeCache::default(),
            },
            &r,
            &mut fell_back,
        )
        .await
        .expect("the registry knows this version");

        assert_eq!(entry.sha1, "a".repeat(40), "the harvested hash is used");
        assert_eq!(entry.size_bytes, 4242);
        assert_eq!(
            fell_back,
            vec!["jei.jar".to_string()],
            "the build is told it did not reach upstream"
        );

        // a version the mirror has never seen still fails, and says both reasons
        let unknown = DeclaredMod {
            source: SourceDecl::Modrinth {
                project_id: "PROJ".into(),
                version_id: "NEVER_HARVESTED".into(),
            },
            ..decl
        };
        let err = resolve_mod(
            &unknown,
            dir.path(),
            "https://mirror.example",
            &Upstream {
                modrinth: &modrinth,
                modrinth_cache: &ModrinthCache::default(),
                curseforge: None,
                curseforge_cache: &CurseForgeCache::default(),
            },
            &r,
            &mut fell_back,
        )
        .await
        .expect_err("nothing to build it from");
        let msg = format!("{err:#}");
        assert!(msg.contains("NEVER_HARVESTED"), "names the version: {msg}");
    }

    #[test]
    fn write_to_cache_refuses_a_removed_sha1() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sha1 = "a".repeat(40);
        // A direct write succeeds while the takedown list is empty...
        write_to_cache(root, &sha1, b"jar").unwrap();
        // ...but once the sha1 is on removed.txt, re-ingest is refused.
        std::fs::write(root.join("removed.txt"), format!("{sha1}\n")).unwrap();
        let err = write_to_cache(root, &sha1, b"jar").unwrap_err();
        assert!(err.to_string().contains("removed-list"), "got {err}");
    }

    #[tokio::test]
    async fn resolve_asset_rejects_traversal_dest() {
        // Every asset funnels through resolve_asset; a config-authored dest with
        // traversal must be refused before it reaches the manifest.
        let decl = DeclaredAsset {
            dest: "../../etc/cron.d/x".into(),
            source: SourceDecl::SmrtStatic {
                rel_path: "ok.png".into(),
            },
            display: None,
        };
        let modrinth = Modrinth::new().unwrap();
        let cache = ModrinthCache::default();
        let err = resolve_asset(
            &decl,
            "pack",
            Path::new("/tmp"),
            "https://m",
            &modrinth,
            &cache,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("safe relative path"), "got {err}");
    }

    /// The field has to be on the wire and say `false`: left out, a launcher
    /// reads it as `true` and locks the resource pack.
    #[tokio::test]
    async fn a_built_asset_says_outright_that_it_is_not_required() {
        let dir = tempfile::tempdir().unwrap();
        let dest = "resourcepacks/x.zip";
        let static_dir = dir.path().join("packs").join("pack").join("static");
        write_to_static(&static_dir, dest, b"zip").unwrap();
        let decl = DeclaredAsset {
            dest: dest.into(),
            source: SourceDecl::SmrtStatic {
                rel_path: dest.into(),
            },
            display: None,
        };
        let entry = resolve_asset(
            &decl,
            "pack",
            dir.path(),
            "https://m",
            &Modrinth::with_base("http://127.0.0.1:1").unwrap(),
            &ModrinthCache::default(),
        )
        .await
        .unwrap();
        assert_eq!(serde_json::to_value(&entry).unwrap()["required"], false);
    }

    #[test]
    fn static_url_percent_encodes_spaces_and_special_chars() {
        let url = static_url(
            "https://smrt.hivens.dev",
            "Industrial",
            "shaderpacks/Chocapic13 V7.1 High.zip",
        );
        assert_eq!(
            url,
            "https://smrt.hivens.dev/v1/packs/Industrial/static/shaderpacks/Chocapic13%20V7.1%20High.zip"
        );
    }

    #[test]
    fn static_url_keeps_segment_boundaries_unencoded() {
        // The "/" between segments stays as path separator, only the
        // segments themselves get encoded. Catches a regression where
        // someone naively percent-encodes the whole rel_path including
        // its slashes.
        let url = static_url("https://m.example", "pack", "a/b c/d.txt");
        assert_eq!(url, "https://m.example/v1/packs/pack/static/a/b%20c/d.txt");
    }

    #[test]
    fn static_url_encodes_parens_and_plus() {
        let url = static_url("https://m.example", "p", "shaderpacks/BSL (v8+).zip");
        // parens stay literal in this set (allowed by RFC 3986 sub-delims
        // and ktor/reqwest parse them fine); plus encodes to %2B because
        // it has special meaning in query strings and some parsers
        // mistranslate it to space.
        assert!(url.contains("BSL%20(v8%2B).zip"), "got {url}");
    }
}
