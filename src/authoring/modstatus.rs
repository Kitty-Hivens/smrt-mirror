//! What each mod a pack declares is, as the editor shows it: its name, the
//! version it is pinned at and on which channel, which side it runs on, and
//! whether a newer build is on offer.
//!
//! The config names a file by a publisher's id, which is all a build needs and
//! nothing a person reads: a row in the editor said `fM515JnW` where it meant
//! "AmbientSounds 6.3.8", and whether anything newer existed was a question
//! only the API could answer. This answers it for the whole pack at once, with
//! one request per publisher rather than one per mod.
//!
//! An update is offered on the beta and release channels only. An alpha is a
//! build its author does not stand behind yet; it stays reachable through the
//! version listing, where it is picked on purpose rather than offered.
//!
//! A publisher that does not answer leaves its mods without a version or an
//! offer, and is named in `unanswered`: "nothing newer" and "could not ask" are
//! different answers, and an editor must not show the first for the second.

use super::curseforge::{self, CurseForge};
use super::modrinth::Modrinth;
use super::resolve::classify_pack;
use crate::domain::{EnvSupport, PackConfig, PackManifest, SideClass, SourceDecl};
use crate::registry::{Registry, queries};
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use ts_rs::TS;

/// The channels an update is offered on.
const OFFERED_CHANNELS: [&str; 2] = ["release", "beta"];

/// Loader names Modrinth indexes builds under. A pack's loader chain also holds
/// forks (`cleanroom`, `lwjgl3ify`) whose mods are published for their base.
const MODRINTH_LOADERS: [&str; 4] = ["forge", "neoforge", "fabric", "quilt"];

/// One declared mod, described.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "bindings/")]
pub struct ModStatus {
    pub filename: String,
    /// The declaration's source type, as the config writes it.
    pub source: String,
    /// What the mod is called: the publisher's project name, else the
    /// registry's. Absent when nobody has named it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    /// The Modrinth project, or the CurseForge project as a string: what the
    /// version listing for this mod is asked of.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    /// The version pinned, in the publisher's words.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub version: Option<String>,
    /// `release` | `beta` | `alpha`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub channel: Option<String>,
    /// When the pinned version was published (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub published: Option<String>,
    /// `client` | `server` | `both`, from the last build where it has one,
    /// else from the registry's classification.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub side: Option<String>,
    /// Whether the last build locked it required. Absent for a mod not built
    /// yet: required-ness is derived at build time, not declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub required: Option<bool>,
    pub default_enabled: bool,
    pub pulled: bool,
    /// The newest beta or release that runs here, when it is newer than the pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub update: Option<ModCandidate>,
    /// Whether this mod's publisher was asked for updates at all. False for a
    /// source with no listing to ask (a mirror cache jar, a GitHub release), so
    /// "no update" is not claimed where nobody looked.
    pub update_checked: bool,
}

/// A build a mod could move to.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "bindings/")]
pub struct ModCandidate {
    /// Modrinth's version id, for a Modrinth pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub version_id: Option<String>,
    /// CurseForge's file id, for a CurseForge pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub file_id: Option<i64>,
    pub label: String,
    pub channel: String,
    pub published: String,
}

/// Every declared mod of a pack, described.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "bindings/")]
pub struct PackModStatus {
    pub mods: Vec<ModStatus>,
    /// Publishers that did not answer (`modrinth`, `curseforge`). Their mods
    /// carry no version and no offer, which is "could not ask", not "nothing
    /// newer".
    pub unanswered: Vec<String>,
}

/// What the registry knows that the publishers do not: the loader chain, each
/// mod's side, and the version and name of a jar the mirror holds.
struct Local {
    chain: HashSet<String>,
    side: HashMap<String, SideClass>,
    cached: HashMap<String, (String, Option<String>)>,
}

fn local(registry: &Registry, cfg: &PackConfig) -> Result<Local> {
    registry.with_conn(|c| {
        let chain = queries::loader_chain(c, &cfg.loader.name)?;
        let side = classify_pack(c, cfg)?
            .into_iter()
            .filter_map(|(f, cl)| cl.side.map(|s| (f, s)))
            .collect();
        let mut cached = HashMap::new();
        for m in &cfg.mods {
            let sha = match &m.source {
                SourceDecl::SmrtCache { sha1 } => Some(sha1.clone()),
                SourceDecl::Github { repo, tag, asset } => {
                    queries::github_asset(c, repo, tag, asset)?.map(|(s, _)| s)
                }
                _ => None,
            };
            let Some(sha) = sha else { continue };
            if let Some((_, mod_id, version)) = queries::artifact_by_sha1(c, &sha)? {
                let name = Some(queries::graph_node_for(c, mod_id)?.name);
                cached.insert(m.filename.clone(), (version, name));
            }
        }
        Ok(Local {
            chain,
            side,
            cached,
        })
    })
}

fn side_word(s: SideClass) -> &'static str {
    match s {
        SideClass::Client => "client",
        SideClass::Server => "server",
        SideClass::Both => "both",
    }
}

/// Describe every mod `cfg` declares. `manifest` is the pack's last build, for
/// what only a build knows (required-ness, the side it settled on).
pub async fn pack_mod_status(
    cfg: &PackConfig,
    manifest: Option<&PackManifest>,
    registry: &Arc<Registry>,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
) -> Result<PackModStatus> {
    let reg = registry.clone();
    let for_local = cfg.clone();
    let local = tokio::task::spawn_blocking(move || local(&reg, &for_local))
        .await
        .map_err(|e| anyhow::anyhow!("mod status task: {e}"))??;
    let built: HashMap<&str, &crate::domain::ModEntry> = manifest
        .map(|m| m.mods.iter().map(|e| (e.filename.as_str(), e)).collect())
        .unwrap_or_default();
    let mut unanswered = Vec::new();

    let mut rows: Vec<ModStatus> = cfg
        .mods
        .iter()
        .map(|m| {
            let entry = built.get(m.filename.as_str());
            let side = entry
                .and_then(|e| e.env.as_ref())
                .map(|env| match (env.client, env.server) {
                    (EnvSupport::Unsupported, _) => "server",
                    (_, EnvSupport::Unsupported) => "client",
                    _ => "both",
                })
                .or_else(|| local.side.get(&m.filename).copied().map(side_word))
                .map(str::to_string);
            let (version, name) = local
                .cached
                .get(&m.filename)
                .cloned()
                .map(|(v, n)| (Some(v), n))
                .unwrap_or((None, None));
            let (source, version) = match &m.source {
                SourceDecl::Github { tag, .. } => ("github", Some(tag.clone())),
                SourceDecl::Modrinth { .. } => ("modrinth", None),
                SourceDecl::CurseForge { .. } => ("curseforge", None),
                SourceDecl::SmrtCache { .. } => ("smrt_cache", version),
                SourceDecl::SmrtStatic { .. } => ("smrt_static", None),
            };
            ModStatus {
                filename: m.filename.clone(),
                source: source.to_string(),
                name,
                project_id: None,
                version,
                channel: None,
                published: None,
                side,
                required: entry.map(|e| e.required),
                default_enabled: m.default_enabled,
                pulled: m.pulled,
                update: None,
                update_checked: false,
            }
        })
        .collect();

    // ── Modrinth: three requests for the whole pack ──
    let pins: Vec<(usize, String, String)> = cfg
        .mods
        .iter()
        .enumerate()
        .filter_map(|(i, m)| match &m.source {
            SourceDecl::Modrinth {
                project_id,
                version_id,
            } => Some((i, project_id.clone(), version_id.clone())),
            _ => None,
        })
        .collect();
    if !pins.is_empty() {
        let answered = describe_modrinth(&pins, cfg, &local, modrinth, &mut rows).await;
        if let Err(e) = answered {
            tracing::warn!(error = %format!("{e:#}"), "mod status: modrinth did not answer");
            unanswered.push("modrinth".to_string());
        }
    }

    // ── CurseForge: a listing per project ──
    let cf_pins: Vec<(usize, i64, i64)> = cfg
        .mods
        .iter()
        .enumerate()
        .filter_map(|(i, m)| match &m.source {
            SourceDecl::CurseForge {
                project_id,
                file_id,
            } => Some((i, *project_id, *file_id)),
            _ => None,
        })
        .collect();
    if !cf_pins.is_empty() {
        let answered = match curseforge {
            Some(cf) => describe_curseforge(&cf_pins, cfg, cf, &mut rows).await,
            None => Err(anyhow::anyhow!("no curseforge key")),
        };
        if let Err(e) = answered {
            tracing::warn!(error = %format!("{e:#}"), "mod status: curseforge did not answer");
            unanswered.push("curseforge".to_string());
        }
    }

    Ok(PackModStatus {
        mods: rows,
        unanswered,
    })
}

async fn describe_modrinth(
    pins: &[(usize, String, String)],
    cfg: &PackConfig,
    local: &Local,
    modrinth: &Modrinth,
    rows: &mut [ModStatus],
) -> Result<()> {
    let version_ids: Vec<String> = pins.iter().map(|(_, _, v)| v.clone()).collect();
    let versions = modrinth.versions_by_ids(&version_ids).await?;
    let mut project_ids: Vec<String> = pins.iter().map(|(_, p, _)| p.clone()).collect();
    project_ids.sort();
    project_ids.dedup();
    let projects = modrinth.projects_by_ids(&project_ids).await?;

    let loaders: Vec<String> = MODRINTH_LOADERS
        .iter()
        .filter(|l| local.chain.contains(**l))
        .map(|l| l.to_string())
        .collect();
    let hashes: Vec<String> = pins
        .iter()
        .filter_map(|(_, _, v)| versions.get(v))
        .filter_map(|v| v.primary_file().map(|f| f.hashes.sha1.clone()))
        .collect();
    let latest = modrinth
        .latest_for_files(
            &hashes,
            &loaders,
            std::slice::from_ref(&cfg.minecraft_version),
            &OFFERED_CHANNELS,
        )
        .await?;

    for (i, project_id, version_id) in pins {
        let row = &mut rows[*i];
        row.project_id = Some(project_id.clone());
        row.update_checked = true;
        if let Some(p) = projects.get(project_id) {
            row.name = Some(p.title.clone());
        }
        let Some(pinned) = versions.get(version_id) else {
            continue;
        };
        row.version = Some(pinned.version_number.clone());
        row.channel = Some(pinned.version_type.clone()).filter(|c| !c.is_empty());
        row.published = Some(pinned.date_published.clone()).filter(|d| !d.is_empty());
        let newest = pinned
            .primary_file()
            .and_then(|f| latest.get(&f.hashes.sha1));
        if let Some(n) = newest
            && n.id != pinned.id
            && n.date_published > pinned.date_published
        {
            row.update = Some(ModCandidate {
                version_id: Some(n.id.clone()),
                file_id: None,
                label: n.version_number.clone(),
                channel: n.version_type.clone(),
                published: n.date_published.clone(),
            });
        }
    }
    Ok(())
}

async fn describe_curseforge(
    pins: &[(usize, i64, i64)],
    cfg: &PackConfig,
    cf: &CurseForge,
    rows: &mut [ModStatus],
) -> Result<()> {
    let mut ids: Vec<i64> = pins.iter().map(|(_, p, _)| *p).collect();
    ids.sort();
    ids.dedup();
    let names = cf.project_names(&ids).await?;
    let loader = curseforge::loader_type(&cfg.loader.name);
    for (i, project_id, file_id) in pins {
        let files = cf
            .project_files(*project_id, Some(&cfg.minecraft_version), loader)
            .await?;
        let row = &mut rows[*i];
        row.project_id = Some(project_id.to_string());
        row.update_checked = true;
        row.name = names.get(project_id).cloned();
        let pinned = match files.iter().find(|f| f.file_id == *file_id) {
            Some(f) => Some((
                f.display_name.clone(),
                f.channel.clone(),
                f.published.clone(),
            )),
            // older than the listing reaches: name it, but nothing it lists is
            // known to be newer than a file it does not show
            None => cf
                .file(*project_id, *file_id)
                .await
                .ok()
                .map(|f| (f.display_name, String::new(), String::new())),
        };
        let Some((label, channel, published)) = pinned else {
            continue;
        };
        row.version = Some(label);
        row.channel = Some(channel).filter(|c| !c.is_empty());
        row.published = Some(published.clone()).filter(|d| !d.is_empty());
        if published.is_empty() {
            continue;
        }
        let newest = files
            .iter()
            .filter(|f| OFFERED_CHANNELS.contains(&f.channel.as_str()))
            .max_by(|a, b| a.published.cmp(&b.published));
        if let Some(n) = newest
            && n.file_id != *file_id
            && n.published > published
        {
            row.update = Some(ModCandidate {
                version_id: None,
                file_id: Some(n.file_id),
                label: n.display_name.clone(),
                channel: n.channel.clone(),
                published: n.published.clone(),
            });
        }
    }
    Ok(())
}

// ── one mod's versions, for the picker ──

/// One build of a mod, as the version picker lists it.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "bindings/")]
pub struct ModVersion {
    /// Modrinth's version id, for a Modrinth mod.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub version_id: Option<String>,
    /// CurseForge's file id, for a CurseForge mod.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub file_id: Option<i64>,
    pub label: String,
    pub channel: String,
    pub published: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub changelog: Option<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub size_bytes: Option<u64>,
    /// Built for this pack's game version and a loader it runs. The rest are
    /// listed and marked rather than dropped, so "there is no build for me"
    /// and "there is one, for something else" stay two different answers.
    pub compatible: bool,
    /// The build the pack pins now.
    pub current: bool,
}

/// Every build of the mod behind `filename`, newest first.
pub async fn mod_versions(
    cfg: &PackConfig,
    filename: &str,
    chain: &HashSet<String>,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
) -> Result<Vec<ModVersion>> {
    let Some(m) = cfg.mods.iter().find(|m| m.filename == filename) else {
        anyhow::bail!("{filename} is not declared in this pack");
    };
    match &m.source {
        SourceDecl::Modrinth {
            project_id,
            version_id,
        } => {
            let mut all = modrinth.project_versions(project_id, None).await?;
            all.sort_by(|a, b| b.date_published.cmp(&a.date_published));
            Ok(all
                .into_iter()
                .map(|v| {
                    let compatible = v.game_versions.contains(&cfg.minecraft_version)
                        && v.loaders.iter().any(|l| chain.contains(l));
                    ModVersion {
                        current: &v.id == version_id,
                        version_id: Some(v.id.clone()),
                        file_id: None,
                        size_bytes: v.primary_file().map(|f| f.size),
                        label: v.version_number,
                        channel: v.version_type,
                        published: v.date_published,
                        changelog: v.changelog.filter(|c| !c.trim().is_empty()),
                        game_versions: v.game_versions,
                        loaders: v.loaders,
                        compatible,
                    }
                })
                .collect())
        }
        SourceDecl::CurseForge {
            project_id,
            file_id,
        } => {
            let Some(cf) = curseforge else {
                anyhow::bail!("this mirror has no CurseForge key");
            };
            let files = cf.project_files(*project_id, None, None).await?;
            Ok(files
                .into_iter()
                .map(|f| {
                    // CurseForge lists game versions and loader names together
                    let lower: Vec<String> = f
                        .game_versions
                        .iter()
                        .map(|g| g.to_ascii_lowercase())
                        .collect();
                    let loaders: Vec<String> = lower
                        .iter()
                        .filter(|g| MODRINTH_LOADERS.contains(&g.as_str()))
                        .cloned()
                        .collect();
                    let compatible = f.game_versions.contains(&cfg.minecraft_version)
                        && loaders.iter().any(|l| chain.contains(l));
                    ModVersion {
                        current: f.file_id == *file_id,
                        version_id: None,
                        file_id: Some(f.file_id),
                        label: f.display_name,
                        channel: f.channel,
                        published: f.published,
                        changelog: None,
                        game_versions: f
                            .game_versions
                            .into_iter()
                            .filter(|g| {
                                !MODRINTH_LOADERS.contains(&g.to_ascii_lowercase().as_str())
                            })
                            .collect(),
                        loaders,
                        size_bytes: Some(f.size_bytes),
                        compatible,
                    }
                })
                .collect())
        }
        _ => anyhow::bail!("{filename} is not pinned from a publisher that lists versions"),
    }
}

// ── a version, judged before it is chosen ──

/// What moving `filename` to a build would do to the pack.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = "bindings/")]
pub struct CandidateCheck {
    /// The version the build declares for itself, which is what other mods'
    /// windows are held against. Absent when it declares none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub version: Option<String>,
    pub issues: Vec<super::resolve::CandidateIssue>,
}

/// Fetch the build, read what it declares, drop the bytes, and judge it against
/// the pack. The jar is read the way the harvest reads one and kept no longer.
pub async fn check_candidate(
    cfg: &PackConfig,
    filename: &str,
    version_id: Option<&str>,
    file_id: Option<i64>,
    registry: &Arc<Registry>,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
) -> Result<CandidateCheck> {
    let Some(m) = cfg.mods.iter().find(|m| m.filename == filename) else {
        anyhow::bail!("{filename} is not declared in this pack");
    };
    let (url, sha1) = match (&m.source, version_id, file_id) {
        (SourceDecl::Modrinth { project_id, .. }, Some(v), _) => {
            let version = modrinth.project_version(project_id, v).await?;
            let file = version
                .primary_file()
                .ok_or_else(|| anyhow::anyhow!("version {v} has no file"))?;
            (file.url.clone(), Some(file.hashes.sha1.clone()))
        }
        (SourceDecl::CurseForge { project_id, .. }, _, Some(f)) => {
            let Some(cf) = curseforge else {
                anyhow::bail!("this mirror has no CurseForge key");
            };
            let info = cf.file(*project_id, f).await?;
            let Some(url) = info.download_url else {
                anyhow::bail!("its author does not let the file be fetched by others");
            };
            (url, info.sha1)
        }
        _ => anyhow::bail!("name a version of {filename}'s own project"),
    };
    let bytes = modrinth.fetch_bytes(&url).await?;
    if let Some(expected) = sha1 {
        let got = {
            use sha1::{Digest, Sha1};
            hex::encode(Sha1::digest(&bytes))
        };
        if !got.eq_ignore_ascii_case(&expected) {
            anyhow::bail!("the file fetched is not the one published (sha1 {got})");
        }
    }
    let reg = registry.clone();
    let cfg = cfg.clone();
    let filename = filename.to_string();
    tokio::task::spawn_blocking(move || {
        let builds = super::harvest::read_jar(&bytes).builds;
        reg.with_conn(|c| {
            let chain = queries::loader_chain(c, &cfg.loader.name)?;
            let mut build: Option<crate::registry::model::BuildFacts> = None;
            for b in builds.into_iter().filter(|b| chain.contains(&b.loader)) {
                match &mut build {
                    Some(x) => x.merge(b),
                    None => build = Some(b),
                }
            }
            let Some(build) = build else {
                return Ok(CandidateCheck {
                    version: None,
                    issues: Vec::new(),
                });
            };
            let issues = super::resolve::check_candidate(c, &cfg, &filename, &build)?;
            Ok(CandidateCheck {
                version: build.version.clone(),
                issues,
            })
        })
    })
    .await
    .map_err(|e| anyhow::anyhow!("candidate check task: {e}"))?
}

/// The loader chain of a pack, for a caller outside a registry task.
pub async fn loader_chain(registry: &Arc<Registry>, loader: &str) -> Result<HashSet<String>> {
    let reg = registry.clone();
    let loader = loader.to_string();
    tokio::task::spawn_blocking(move || reg.with_conn(|c| queries::loader_chain(c, &loader)))
        .await
        .map_err(|e| anyhow::anyhow!("loader chain task: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{DeclaredMod, LoaderSpec, PackTier, Visibility};

    fn pack(mods: Vec<DeclaredMod>) -> PackConfig {
        PackConfig {
            pack_id: "p".into(),
            display_name: "P".into(),
            tagline: String::new(),
            minecraft_version: "1.21.1".into(),
            loader: LoaderSpec {
                name: "neoforge".into(),
                version: "21.1.248".into(),
            },
            java_major: 21,
            version: None,
            tags: vec![],
            featured: false,
            mods,
            assets: vec![],
            auth: None,
            pack_meta: Default::default(),
            owner: 0,
            tier: PackTier::Official,
            visibility: Visibility::Published,
            fork_of: None,
        }
    }

    fn modrinth(filename: &str, project: &str, version: &str) -> DeclaredMod {
        DeclaredMod {
            filename: filename.into(),
            default_enabled: true,
            source: SourceDecl::Modrinth {
                project_id: project.into(),
                version_id: version.into(),
            },
            display: None,
            slug: None,
            pulled: false,
        }
    }

    fn version(
        id: &str,
        project: &str,
        label: &str,
        channel: &str,
        date: &str,
        sha: &str,
    ) -> String {
        format!(
            r#"{{"id":"{id}","project_id":"{project}","name":"{label}","version_number":"{label}",
               "version_type":"{channel}","date_published":"{date}","game_versions":["1.21.1"],
               "loaders":["neoforge"],"files":[{{"hashes":{{"sha1":"{sha}"}},"url":"http://x/{sha}.jar",
               "filename":"{sha}.jar","primary":true,"size":10}}]}}"#
        )
    }

    // The whole pack in three requests: names, the pinned versions, and the
    // newest beta or release per file. An offer is made only when the newest is
    // newer than the pin; a pin already at the newest gets none.
    #[tokio::test]
    async fn a_pack_is_described_and_offered_what_is_newer() {
        let pinned_spr = version(
            "v151",
            "spr",
            "1.5.1",
            "alpha",
            "2025-09-25T00:00:00Z",
            "aaa",
        );
        let pinned_vc = version(
            "vc27",
            "vc",
            "2.6.27",
            "release",
            "2026-10-28T00:00:00Z",
            "bbb",
        );
        let newest_spr = version(
            "v152",
            "spr",
            "1.5.2",
            "beta",
            "2026-10-21T00:00:00Z",
            "ccc",
        );
        let routes = vec![
            (
                "/v2/version_files/update".to_string(),
                format!(r#"{{"aaa":{newest_spr},"bbb":{pinned_vc}}}"#),
            ),
            (
                "/v2/versions".to_string(),
                format!("[{pinned_spr},{pinned_vc}]"),
            ),
            (
                "/v2/projects".to_string(),
                r#"[{"id":"spr","slug":"spr","title":"Sound Physics Remastered","team":"t"},
                    {"id":"vc","slug":"vc","title":"Simple Voice Chat","team":"t"}]"#
                    .to_string(),
            ),
        ];
        let base = super::super::curseforge::stub(routes).await;
        let mr = Modrinth::with_base(&base).unwrap();
        let registry = Arc::new(Registry::open_in_memory().unwrap());
        let cfg = pack(vec![
            modrinth("spr.jar", "spr", "v151"),
            modrinth("vc.jar", "vc", "vc27"),
        ]);
        let status = pack_mod_status(&cfg, None, &registry, &mr, None)
            .await
            .unwrap();
        assert!(status.unanswered.is_empty(), "{:?}", status.unanswered);
        let spr = &status.mods[0];
        assert_eq!(spr.name.as_deref(), Some("Sound Physics Remastered"));
        assert_eq!(spr.version.as_deref(), Some("1.5.1"));
        assert_eq!(spr.channel.as_deref(), Some("alpha"));
        let up = spr.update.as_ref().expect("1.5.2 is newer");
        assert_eq!(up.version_id.as_deref(), Some("v152"));
        assert_eq!(up.channel, "beta");
        let vc = &status.mods[1];
        assert!(vc.update.is_none(), "already the newest: {:?}", vc.update);
        assert!(vc.update_checked);
    }

    // A publisher that does not answer is named, and its mods are left without
    // a version rather than reported as having nothing newer.
    #[tokio::test]
    async fn a_publisher_that_does_not_answer_is_said() {
        let base = super::super::curseforge::stub(vec![]).await;
        let mr = Modrinth::with_base(&base).unwrap();
        let registry = Arc::new(Registry::open_in_memory().unwrap());
        let cfg = pack(vec![modrinth("spr.jar", "spr", "v151")]);
        let status = pack_mod_status(&cfg, None, &registry, &mr, None)
            .await
            .unwrap();
        assert_eq!(status.unanswered, vec!["modrinth".to_string()]);
        assert!(status.mods[0].version.is_none());
        assert!(status.mods[0].update.is_none());
    }
}
