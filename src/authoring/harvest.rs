//! Registry harvest: scan the cache + published manifests, read each jar in a
//! single pass (bytecode graph + side, declared metadata, mcmod.info),
//! batch-resolve Modrinth identity, and reconcile it all into the registry. The
//! scan (FS + network) is async, with the per-jar parsing offloaded to a blocking
//! task; the write (`write_scan`) is a pure, transactional DB step unit-tested
//! without I/O.
//!
//! Harvest-only: it writes `source = harvested | jar-meta | inferred | modrinth`
//! rows (plus `curator` from published conflicts) and never clobbers authored
//! ones. Dependency facts come by trust: Modrinth `version.dependencies`
//! (authoritative for a Modrinth mod that declares any -- targets in the
//! `modrinth:<project_id>` selector namespace), else the jar's own declaration
//! (mcmod.info, or modern mods.toml / neoforge.mods.toml / fabric.mod.json) plus
//! bytecode inference. The derived layers (inferred + modrinth) are rebuilt each
//! run; consuming them into a resolver is separate (#42).

use super::archive::read_zip_entry;
use super::bytecode;
use super::classfile::parse_class;
use super::curator::{
    JarFacts, McModInfo, clean_mc_version, mcmod_hard_deps, mcmod_modids, parse_mcmod_info,
};
use super::curseforge::{self, CurseForge, FileInfo};
use super::mixinscan;
use super::modmeta;
use super::modrinth::{Modrinth, Project};
use crate::registry::model::{BuildFacts, EmbeddedMod, RelKind, Severity, Source};
use crate::registry::{Registry, queries, upsert};
use crate::storage::Storage;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A cached/manifested jar reduced to the facts the registry needs.
#[derive(Clone)]
pub struct JarSeed {
    pub sha1: String,
    pub size_bytes: i64,
    pub modid: Option<String>,
    // Every modid the jar's mcmod.info declares when it bundles more than one mod
    // (ForgeMultipart, ProjectRed, ReplayMod). Each becomes a modid alias on the
    // jar's mod, so a dependency on a bundled modid resolves to the jar shipping it.
    // Empty for a single-mod jar (its one modid is already `modid`).
    pub extra_modids: Vec<String>,
    pub version: Option<String>,
    pub project_id: Option<String>,
    pub loaders: Vec<String>,
    pub mc_versions: Vec<String>,
    pub requires: Vec<String>, // jar-meta dep modids (pseudo-deps filtered out)
    pub filename: Option<String>,
    // human metadata for the panel's mod browser: display name (jar-meta name ->
    // Modrinth title), Modrinth slug, author (jar-meta authorList -> team owner).
    pub name: Option<String>,
    pub author: Option<String>,
    pub slug: Option<String>,
    // Modrinth version id (from the sha1 lookup), so a build's Modrinth-sourced
    // mod can be re-added as a Modrinth source, not a non-existent cache jar.
    pub modrinth_version_id: Option<String>,
    // Release channel (release/beta/dev/unknown): from Modrinth version_type when
    // known, else unknown -- a jar carries no reliable channel of its own.
    pub channel: Option<String>,
    // Bytecode-derived facts (empty for a jar with no local bytes, e.g. a
    // Modrinth-only mod). owned_packages seed the package->owner index; the ref
    // sets become inferred requires/optional_dep edges once that index is built.
    pub owned_packages: Vec<String>,
    /// Binary names of every class the jar carries, for the digest that answers
    /// "does this artifact still have class C?" (#145). Empty for a jar with no
    /// local bytes, which reads as "cannot answer".
    pub class_names: Vec<String>,
    /// `(config, needed binary name)` for every `required` mixin config (#145).
    pub mixin_needs: Vec<(String, String)>,
    pub hard_refs: Vec<String>,
    pub optional_refs: Vec<String>,
    // Derived classification (stage D): what the jar is and how it must match
    // the server. `kind = None` means the jar was never scanned (no local
    // bytes), which is different from a scanned jar the classifier could not
    // decide (kind present, side/policy None).
    pub side: Option<String>,
    pub side_confidence: Option<String>,
    pub match_policy: Option<String>,
    pub kind: Option<String>,
    // Modrinth `version.dependencies` for a Modrinth-identified jar. This is
    // Modrinth's curated dependency graph -- more reliable than either a jar
    // declaration or bytecode -- so it is authoritative and suppresses every
    // other dependency source for the same mod. Includes external dependencies
    // (no target project, a bare file name): the hybrid case.
    pub modrinth_deps: Vec<ModrinthDepSeed>,
    // Modern declared deps (mods.toml / neoforge.mods.toml / fabric.mod.json):
    // typed, version-ranged. Emitted for a non-Modrinth jar; the target modid,
    // its relation kind, and an optional version range.
    pub declared_deps: Vec<(String, RelKind, Option<Severity>, Option<String>)>,
    /// `(loader, range)` windows the jar declares on the loader build itself
    /// (#164). `None` when this pass never opened the jar -- a Modrinth-only
    /// mod, whose window the loader-window check reads by range instead --
    /// which is not the same as a jar that opened and declared none.
    pub loader_reqs: Option<Vec<(String, String)>>,
    // JVM runtime languages (scala/kotlin) the jar needs on the classpath but a
    // modern-fork loader does not bundle, and those it provides itself. Emitted
    // as `runtime:<lang>` capability requires/provides so the resolver flags a
    // pack whose scala/kotlin mods have no provider (Scalar). See bytecode.rs.
    pub needs_runtime: Vec<String>,
    pub provides_runtime: Vec<String>,
    /// The mods this jar embeds, from this pass's read or the last one
    /// recorded. `None` when no harvest has opened the jar for it, which is not
    /// the same as a jar that embeds nothing.
    pub embedded: Option<Vec<EmbeddedMod>>,
    /// Whether `embedded` was read in this pass, and so is to be recorded.
    pub embedded_read: bool,
    /// The jar's builds, when this pass read the jar. `None` leaves what an
    /// earlier read recorded in place.
    pub builds: Option<Vec<BuildFacts>>,
}

/// One Modrinth version dependency as the seed carries it: the target project
/// (`None` for an external dependency), its type, a pinned version id, and the
/// external file name when the target lives outside Modrinth.
#[derive(Clone, Default)]
pub struct ModrinthDepSeed {
    pub project_id: Option<String>,
    pub dep_type: String,
    pub version_id: Option<String>,
    pub file_name: Option<String>,
}

pub struct BuildModSeed {
    pub sha1: String,
    pub filename: String,
    pub required: bool,
    pub default_enabled: bool,
}

pub struct PackSeed {
    pub pack_id: String,
    pub pack_version: String,
    pub mc_version: String,
    pub loader_id: Option<String>,
    pub loader_version: Option<String>,
    pub java_major: Option<i64>,
    pub fingerprint: Option<String>,
    pub mods: Vec<BuildModSeed>,
    pub conflicts: Vec<(String, String)>, // (a_sha1, b_sha1), from display.incompatible_with
}

/// Which bytes one GitHub release asset is.
pub struct GithubPin {
    pub repo: String,
    pub tag: String,
    pub asset: String,
    pub sha1: String,
    pub size: u64,
}

#[derive(Default)]
pub struct ScanData {
    pub jars: Vec<JarSeed>,
    pub packs: Vec<PackSeed>,
    /// `sha1 -> (fingerprint, what CurseForge said)`, for the cached jars this
    /// scan put the question to. An entry whose match is `None` is the useful
    /// negative: asked, published nowhere. Absent means not asked this run.
    pub curseforge: HashMap<String, (u32, Option<curseforge::Match>)>,
    /// Forge modids learned this scan by fetching a Modrinth re-upload's jar (a
    /// mod present only via Modrinth, whose bytes are not in the local cache).
    pub modrinth_modids_learned: usize,
    /// `project_id -> slug` for every Modrinth project named as a dependency
    /// target, so `write_scan` can link a `modrinth:<project>` dependency to a
    /// self-hosted provider whose forge modid matches the project slug.
    pub dep_project_slugs: HashMap<String, String>,
    /// `project_id -> (client_side, server_side)` for every project object this
    /// scan fetched. Applied by `write_scan` through the `modrinth` alias once
    /// aliases are settled, so the flags land on whatever mod owns the project
    /// -- including a self-hosted provider linked to it by slug.
    pub project_envs: HashMap<String, (String, String)>,
    /// GitHub release assets this scan fetched, and which bytes each turned out
    /// to be. The row is the pin, read backwards by the resolve: unlike a
    /// CurseForge file, nothing upstream publishes an asset's hash, so reading
    /// it is the only way to learn one.
    pub github: Vec<GithubPin>,
    /// Whether the Modrinth sha1-identity leg of this scan actually answered.
    /// False on an error AND on a suspiciously empty answer (hashes sent,
    /// nothing matched -- the shape a degraded upstream returns): `write_scan`
    /// then keeps the last good `modrinth` relations instead of wiping the
    /// layer and rewriting it with nothing.
    pub modrinth_leg_ok: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct HarvestReport {
    pub jars_scanned: usize,
    pub jars_no_identity: usize,
    pub mods: i64,
    pub mod_versions: i64,
    pub relations: i64,
    pub packs: usize,
    pub builds: i64,
    /// Bytecode-derived hard-dependency edges written this harvest.
    pub inferred_requires: i64,
    /// Bytecode-derived optional-dependency edges written this harvest.
    pub inferred_optional: i64,
    /// Jars whose client/server side was derived from the bytecode.
    pub sides_derived: i64,
    /// Jars whose server-match policy was derived from the bytecode.
    pub match_policies_derived: i64,
    /// Scanned jars classified as not-a-mod (coremod / bare library).
    pub non_mod_jars: i64,
    /// Dependency edges taken from Modrinth `version.dependencies` this harvest.
    pub modrinth_deps: i64,
    /// Typed dependency edges taken from modern declared metadata (mods.toml /
    /// neoforge.mods.toml / fabric.mod.json) this harvest.
    pub declared_deps: i64,
    /// Forge modids learned this harvest by reading a Modrinth re-upload's jar, so
    /// a modid-keyed dependency (an addon requiring `ic2`) resolves to the mod the
    /// pack ships from Modrinth. Fetched once per mod, then cached as an alias.
    pub modrinth_modids_learned: usize,
    /// Self-hosted mods linked to a Modrinth project this harvest, so a
    /// `modrinth:<project>` dependency resolves to a provider the mirror re-hosts
    /// under its forge modid (a project-keyed dep pointing at a self-hosted jar).
    pub modrinth_selfhost_links: i64,
    /// Identity splits folded this harvest by matching a Modrinth mod's slug to
    /// another mod's forge modid (the two-jar re-upload case no artifact bridges).
    pub identities_reconciled: i64,
    /// `loader:<name>` capabilities emitted this harvest for known bridge mods,
    /// so a foreign-loader artifact a connector carries reads as carried rather
    /// than as dead weight.
    pub loader_bridges: i64,
}

/// Confidence rank for modern-manifest declared deps: above the shared
/// `jar-meta` rank (mcmod.info), below `authored`, so per-target dedup prefers
/// the loader-enforced declaration when a dual-metadata jar carries both.
const MANIFEST_DEP_RANK: i64 = 55;

/// Mods that expose an *optional* integration API -- item viewers and probe/
/// tooltip mods. A jar references one of these from a plugin class (`@JeiPlugin`
/// and the like) that the host loads only when present, so a *bytecode-inferred*
/// reference to it is a dormant integration, not a hard dependency (FTB Library
/// references JEI from its plugin but runs fine on REI). A mod that truly requires
/// one declares it in its metadata, which yields a declared edge that stays hard --
/// this downgrade only touches the inferred kind.
const INTEGRATION_HOSTS: &[&str] = &[
    "jei",
    "roughlyenoughitems",
    "emi",
    "jade",
    "waila",
    "hwyla",
    "wthit",
    "theoneprobe",
    // sorting host: containers advertise themselves to it through API
    // annotations and helper signatures, which read as unconditional
    // references at class granularity (Forestry, IronChest)
    "inventorytweaks",
];

/// Whether an edge selector names an [`INTEGRATION_HOSTS`] mod, ignoring a version
/// window (`jei@[...]`) and the `modrinth:` namespace.
fn is_integration_host(target: &str) -> bool {
    let bare = target.split('@').next().unwrap_or(target);
    let bare = bare.strip_prefix("modrinth:").unwrap_or(bare);
    INTEGRATION_HOSTS.contains(&bare)
}

/// Map a Modrinth `version_type` (release/beta/alpha) to a registry channel.
/// alpha collapses to beta (both pre-release); `dev` stays reserved for hand-set
/// developer builds. Unknown types yield None (release stays `unknown`).
/// `Implementation-Version` from a jar MANIFEST.MF -- the value gradle's
/// `${file.jarVersion}` placeholder stands for. Header names are
/// case-insensitive per the jar spec; continuation lines are not handled (a
/// version string never needs one).
fn manifest_implementation_version(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("Implementation-Version")
        {
            let v = value.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn channel_from_version_type(vt: &str) -> Option<String> {
    // Modrinth's own vocabulary, kept verbatim -- the same channel dialect
    // pack builds store, so the whole mirror speaks one set of values.
    match vt {
        "release" | "beta" | "alpha" => Some(vt.to_string()),
        _ => None,
    }
}

fn ae(e: crate::http::ApiError) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

/// Resolve a referenced package prefix to a selector for its owning mod, for an
/// inferred edge from `from_mod_id`. Prefers the owner's modid; falls back to its
/// `modrinth:<project_id>` selector when it has no modid (a Modrinth-only owner),
/// so a package-indexed target is not silently dropped. `None` when the prefix
/// has no single owner, its owner is the referencing mod itself, or the owner has
/// neither identity.
fn resolve_edge_target(
    conn: &Connection,
    prefix: &str,
    from_mod_id: i64,
) -> Result<Option<String>> {
    let Some(owner) = queries::owner_mod_for_prefix(conn, prefix)? else {
        return Ok(None);
    };
    if owner == from_mod_id {
        return Ok(None);
    }
    if let Some(modid) = queries::modid_for_mod(conn, owner)? {
        return Ok(Some(modid));
    }
    Ok(queries::modrinth_id_for_mod(conn, owner)?.map(|pid| format!("modrinth:{pid}")))
}

/// Resolve a Modrinth EXTERNAL dependency's file name to a registry selector:
/// an artifact the mirror knows by that exact filename (its mod's modid, else
/// its `modrinth:` alias), else the filename stem as a case-insensitive modid
/// (`CustomNPCs-1.12.jar` -> `customnpcs`). `None` -> genuinely external.
fn external_dep_selector(conn: &Connection, file_name: &str) -> Result<Option<String>> {
    if let Some(owner) = queries::mod_id_for_filename(conn, file_name)? {
        if let Some(modid) = queries::modid_for_mod(conn, owner)? {
            return Ok(Some(modid));
        }
        if let Some(pid) = queries::modrinth_id_for_mod(conn, owner)? {
            return Ok(Some(format!("modrinth:{pid}")));
        }
    }
    let stem = file_name.trim_end_matches(".jar");
    let stem = stem.split(['-', '_', ' ']).next().unwrap_or(stem);
    if !stem.is_empty() && queries::mod_id_for_selector(conn, stem)?.is_some() {
        return Ok(Some(stem.to_string()));
    }
    Ok(None)
}

/// Map a Modrinth `dependency_type` to a relation kind. `embedded` (a bundled
/// jar-in-jar library) is not an external requirement and yields no edge; an
/// unknown type is ignored.
fn modrinth_rel_kind(dep_type: &str) -> Option<(RelKind, Option<Severity>)> {
    match dep_type {
        "required" => Some((RelKind::Requires, None)),
        "optional" => Some((RelKind::OptionalDep, None)),
        // Modrinth has one incompatibility and means the hard one by it
        "incompatible" => Some((RelKind::Conflicts, Some(Severity::Hard))),
        _ => None,
    }
}

/// What one jar contributes to the mixin check (#145): the classes it carries,
/// and `(config, needed)` for every class its required mixins must resolve.
type MixinReadout = (Vec<String>, Vec<(String, String)>);

/// Everything the harvest reads from one jar. Public so the corpus runner can
/// classify real jars through the exact production path.
pub struct JarReadout {
    pub facts: JarFacts,
    pub bytecode: bytecode::JarBytecode,
    pub modmeta: modmeta::ModMeta,
    pub mcmod: Option<McModInfo>,
    /// Every modid the jar's mcmod.info declares -- more than one when the jar
    /// bundles several mods. Empty when the jar has no mcmod.info.
    pub mcmod_modids: Vec<String>,
    /// What this jar's `required` mixin configs must be able to resolve (#145).
    /// Empty for a jar with no required config, which is most of them.
    pub required_mixins: Vec<mixinscan::RequiredMixins>,
    /// Binary names of every class the jar carries, for the digest that answers
    /// whether an artifact still has a given class (#145).
    pub class_names: Vec<String>,
    /// The mods the jar carries inside itself, as each nested jar it lists
    /// declares itself.
    pub embedded: Vec<EmbeddedMod>,
    /// Every loader the jar serves: its own marker, plus the loaders a Fabric
    /// root reaches through jar-in-jar metadata only Forge and NeoForge read.
    pub loaders: Vec<String>,
    /// One per loader: what the jar's build for that loader declares and what
    /// its code references. The jar itself when it has code, otherwise the
    /// builds it nests.
    pub builds: Vec<BuildFacts>,
    /// Package prefixes of the classes the jar's mixins target. A mixin into
    /// another mod is a reference the constant pool does not carry as a class.
    pub mixin_refs: Vec<String>,
}

/// Open a jar's zip ONCE and derive every fact the harvest needs from it: the
/// loader marker, the bytecode graph + classification, the modern declared
/// metadata, mcmod.info, and the manifest/mixin coremod markers. Replaces
/// several separate zip opens per jar. Best-effort -- a non-zip or truncated
/// jar yields empty facts.
pub fn read_jar(bytes: &[u8]) -> JarReadout {
    read_jar_at(bytes, true)
}

/// [`read_jar`], reading nested builds only when `nest` is set, so a nested
/// jar is read for its own build and no deeper.
fn read_jar_at(bytes: &[u8], nest: bool) -> JarReadout {
    let empty = || JarReadout {
        facts: JarFacts::default(),
        bytecode: bytecode::JarBytecode::default(),
        modmeta: modmeta::ModMeta::default(),
        mcmod: None,
        mcmod_modids: Vec::new(),
        required_mixins: Vec::new(),
        class_names: Vec::new(),
        embedded: Vec::new(),
        loaders: Vec::new(),
        builds: Vec::new(),
        mixin_refs: Vec::new(),
    };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return empty();
    };
    let mut jarjar_meta: Option<Vec<u8>> = None;

    let mut classes = Vec::new();
    let mut mcmod_raw: Option<Vec<u8>> = None;
    let mut mods_toml: Option<Vec<u8>> = None; // neoforge.mods.toml wins over mods.toml
    let mut fabric_json: Option<Vec<u8>> = None;
    let mut has_forge = false;
    let mut has_neoforge = false;
    let mut has_fabric = false;
    let mut impl_version: Option<String> = None;
    let mut signals = bytecode::JarSignals::default();
    let mut mixin_configs: std::collections::HashMap<String, Vec<u8>> =
        std::collections::HashMap::new();
    for i in 0..zip.len() {
        let Ok(mut entry) = zip.by_index(i) else {
            continue;
        };
        if !entry.is_file() {
            continue;
        }
        let Ok(name) = entry.name().map(|n| n.into_owned()) else {
            continue;
        };
        let size = entry.size();
        if name.ends_with(".class") {
            // A jar shipping the runtime classes loose (`scala/...`,
            // `kotlin/...`) puts that language on the classpath itself.
            if let Some(lang) = bytecode::runtime_lang(&name) {
                signals.provided_runtimes.insert(lang.to_string());
            }
            if let Ok(b) = read_zip_entry(&mut entry, size, &name)
                && let Some(info) = parse_class(&b)
            {
                classes.push(info);
            }
            continue;
        }
        if bytecode::is_mixin_config_name(&name) {
            signals.mixin_configs += 1;
            if let Ok(raw) = read_zip_entry(&mut entry, size, &name) {
                mixin_configs.insert(name.clone(), raw);
            }
            continue;
        }
        match name.as_str() {
            "mcmod.info" => {
                has_forge = true;
                mcmod_raw = read_zip_entry(&mut entry, size, &name).ok();
            }
            "META-INF/mods.toml" => {
                has_forge = true;
                if mods_toml.is_none() {
                    mods_toml = read_zip_entry(&mut entry, size, &name).ok();
                }
            }
            "META-INF/neoforge.mods.toml" => {
                has_neoforge = true;
                mods_toml = read_zip_entry(&mut entry, size, &name).ok();
            }
            "fabric.mod.json" => {
                has_fabric = true;
                fabric_json = read_zip_entry(&mut entry, size, &name).ok();
            }
            JARJAR_METADATA => {
                jarjar_meta = read_zip_entry(&mut entry, size, &name).ok();
            }
            "META-INF/MANIFEST.MF" => {
                if let Ok(raw) = read_zip_entry(&mut entry, size, &name) {
                    let (coremod, tweaker) = bytecode::manifest_markers(&raw);
                    signals.manifest_coremod = coremod;
                    signals.manifest_tweaker = tweaker;
                    // A coremod carrying the runtime as `ContainedDeps` hands it
                    // to the classpath at boot -- the Scalar mechanism.
                    signals
                        .provided_runtimes
                        .extend(bytecode::manifest_contained_runtimes(&raw));
                    impl_version = manifest_implementation_version(&raw);
                }
            }
            _ => {}
        }
    }

    let mut modmeta = if let Some(t) = mods_toml.as_deref() {
        std::str::from_utf8(t)
            .map(modmeta::parse_mods_toml)
            .unwrap_or_default()
    } else if let Some(f) = fabric_json.as_deref() {
        modmeta::parse_fabric_json(f)
    } else {
        modmeta::ModMeta::default()
    };
    // A gradle placeholder version (`${file.jarVersion}`) resolves to the jar
    // manifest's Implementation-Version; an unresolvable placeholder is no
    // version at all, never a literal `${...}` string in the registry.
    if modmeta.version.as_deref().is_some_and(|v| v.contains("${")) {
        modmeta.version = impl_version.clone();
    }
    let mcmod = mcmod_raw
        .as_deref()
        .and_then(parse_mcmod_info)
        .filter(|i| !i.modid.is_empty());
    bytecode::apply_fabric_meta(&mut signals, &modmeta);
    signals.meta_identity = mcmod.is_some() || modmeta.modid.is_some();
    signals.display_test_tolerant = modmeta.display_test_tolerant();
    let bytecode = bytecode::aggregate(&classes, &signals);
    // `@Mod` is a Forge-specific annotation, so a jar carrying one is Forge even
    // when it ships no mcmod.info / mods.toml marker file (older mods often do not).
    // The NeoForge marker file is the one loader signal that separates a NeoForge
    // build from a Forge one, so it wins over everything.
    let loader = if has_neoforge {
        Some("neoforge".to_string())
    } else if has_forge || bytecode.mod_id.is_some() {
        Some("forge".to_string())
    } else if has_fabric {
        Some("fabric".to_string())
    } else {
        None
    };
    let class_names: Vec<String> = classes.iter().map(|c| c.this_class.clone()).collect();
    let mut mixin_refs: Vec<String> = Vec::new();
    for target in classes.iter().flat_map(|c| c.mixin_targets.iter()) {
        if let Some(p) = bytecode::package_prefix(target)
            && !mixin_refs.contains(&p)
        {
            mixin_refs.push(p);
        }
    }
    let required_mixins = mixinscan::from_parts(
        mods_toml.as_deref(),
        fabric_json.as_deref(),
        &mixin_configs,
        &classes,
    );

    // Only what a listing names: the loader acts on the listing, not on
    // whatever happens to sit in the directory beside it.
    let mut embedded: Vec<EmbeddedMod> = Vec::new();
    let mut jarjar_loaders: Vec<String> = Vec::new();
    // A jar with no code of its own is a container: the builds it nests are
    // its builds. A jar with code is its own build, and what it nests are
    // libraries it carries, with one exception: a Fabric root (or one with no
    // marker) that lists jar-in-jar for Forge and NeoForge ships its builds for
    // those loaders that way, as `served_loaders` reads it.
    let container = nest && class_names.is_empty();
    let foreign_builds = nest && !matches!(loader.as_deref(), Some("forge" | "neoforge"));
    let mut nested_builds: Vec<BuildFacts> = Vec::new();
    let mut nested =
        |path: &str, listed_version: Option<&str>, jarjar: bool| -> Option<EmbeddedMod> {
            let mut entry = zip.by_name(path).ok()?;
            let size = entry.size();
            let raw = read_zip_entry(&mut entry, size, path).ok()?;
            if container || (jarjar && foreign_builds) {
                let inner = read_jar_at(&raw, false);
                if let Some(b) = build_of(
                    inner.facts.loader.as_deref(),
                    &inner.modmeta,
                    &inner.bytecode,
                    &inner.mixin_refs,
                ) && (container || matches!(b.loader.as_str(), "forge" | "neoforge"))
                {
                    nested_builds.push(b);
                }
            }
            read_nested(&raw, listed_version)
        };
    for (path, listed_version) in jarjar_meta
        .as_deref()
        .map(jarjar_listing)
        .unwrap_or_default()
    {
        if let Some(e) = nested(&path, listed_version.as_deref(), true) {
            if let Some(l) = e.loader.as_deref()
                && matches!(l, "forge" | "neoforge")
                && !jarjar_loaders.iter().any(|x| x == l)
            {
                jarjar_loaders.push(l.to_string());
            }
            embedded.push(e);
        }
    }
    for path in fabric_json
        .as_deref()
        .map(fabric_jar_listing)
        .unwrap_or_default()
    {
        if let Some(e) = nested(&path, None, false) {
            embedded.push(e);
        }
    }
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    embedded.retain(|e| seen.insert((e.modid.clone(), e.loader.clone())));

    let mut builds: Vec<BuildFacts> = Vec::new();
    if nest {
        let own = build_of(loader.as_deref(), &modmeta, &bytecode, &mixin_refs).filter(|b| {
            !class_names.is_empty()
                || !b.requires.is_empty()
                || !b.optional.is_empty()
                || b.language.is_some()
        });
        for b in own.into_iter().chain(nested_builds) {
            match builds.iter_mut().find(|x| x.loader == b.loader) {
                Some(x) => x.merge(b),
                None => builds.push(b),
            }
        }
    }

    // A distribution wrapper declares no mod and carries no classes, only the
    // mod it is published as, nested once per loader (MezzConfig's standalone
    // build). That mod is its identity, read from the nested copy. A jar
    // nesting several different mods stays without one: naming it after any of
    // them would fold distinct mods into one registry identity.
    if mcmod.is_none()
        && modmeta.modid.is_none()
        && bytecode.mod_id.is_none()
        && class_names.is_empty()
        && let Some(first) = embedded.first()
        && embedded.iter().all(|e| e.modid == first.modid)
    {
        modmeta.modid = Some(first.modid.clone());
        if modmeta.version.is_none() {
            modmeta.version = embedded.iter().find_map(|e| e.version.clone());
        }
    }

    JarReadout {
        loaders: served_loaders(loader.as_deref(), &jarjar_loaders),
        facts: JarFacts { loader },
        bytecode,
        modmeta,
        mcmod,
        mcmod_modids: mcmod_raw.as_deref().map(mcmod_modids).unwrap_or_default(),
        required_mixins,
        class_names,
        embedded,
        builds,
        mixin_refs,
    }
}

/// One build's dependency facts: what its manifest declares and what its code
/// owns and references. `None` for a jar with no loader marker, which is no
/// build of anything.
fn build_of(
    loader: Option<&str>,
    meta: &modmeta::ModMeta,
    bc: &bytecode::JarBytecode,
    mixin_refs: &[String],
) -> Option<BuildFacts> {
    let pick = |kind: RelKind| -> Vec<String> {
        meta.deps
            .iter()
            .filter(|d| d.kind == kind)
            .map(|d| d.modid.clone())
            .collect()
    };
    // Kept for required and optional alike: a loader refuses an installed
    // optional dependency outside its window as firmly as a required one.
    let windows = meta
        .deps
        .iter()
        .filter(|d| matches!(d.kind, RelKind::Requires | RelKind::OptionalDep))
        .filter_map(|d| Some((d.modid.clone(), d.version_range.clone()?)))
        .collect();
    Some(BuildFacts {
        loader: loader?.to_string(),
        // an unresolved gradle placeholder names no version at all
        version: meta.version.clone().filter(|v| !v.contains("${")),
        windows,
        requires: pick(RelKind::Requires),
        optional: pick(RelKind::OptionalDep),
        language: meta.language_loader.clone(),
        owned: bc.owned.iter().cloned().collect(),
        refs: bc
            .hard_refs
            .iter()
            .chain(mixin_refs.iter().filter(|p| !bc.owned.contains(*p)))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    })
}

/// Where a Forge or NeoForge jar lists its jar-in-jar.
const JARJAR_METADATA: &str = "META-INF/jarjar/metadata.json";

/// `(path, the version the listing records)` for every jar a jar-in-jar
/// metadata file lists. The recorded version is a fallback for a nested jar
/// whose own metadata leaves it to a build placeholder.
fn jarjar_listing(raw: &[u8]) -> Vec<(String, Option<String>)> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    v["jars"]
        .as_array()
        .map(|jars| {
            jars.iter()
                .filter_map(|j| {
                    let path = j["path"].as_str()?.to_string();
                    let version = j["version"]["artifactVersion"].as_str().map(str::to_string);
                    Some((path, version))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The paths a `fabric.mod.json` lists under `jars`.
fn fabric_jar_listing(raw: &[u8]) -> Vec<String> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    v["jars"]
        .as_array()
        .map(|jars| {
            jars.iter()
                .filter_map(|j| j["file"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// What one nested jar says it is: its modid, version and loader marker, read
/// the way the outer jar's are. One level only. `None` for a jar with no mod
/// metadata, a plain library that satisfies no modid.
fn read_nested(raw: &[u8], listed_version: Option<&str>) -> Option<EmbeddedMod> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(raw)).ok()?;
    let mut read = |name: &str| -> Option<Vec<u8>> {
        let mut entry = zip.by_name(name).ok()?;
        let size = entry.size();
        read_zip_entry(&mut entry, size, name).ok()
    };
    let (meta, loader) = if let Some(t) = read("META-INF/neoforge.mods.toml") {
        (
            std::str::from_utf8(&t).map(modmeta::parse_mods_toml).ok(),
            Some("neoforge"),
        )
    } else if let Some(t) = read("META-INF/mods.toml") {
        (
            std::str::from_utf8(&t).map(modmeta::parse_mods_toml).ok(),
            Some("forge"),
        )
    } else if let Some(f) = read("fabric.mod.json") {
        (Some(modmeta::parse_fabric_json(&f)), Some("fabric"))
    } else {
        (None, None)
    };
    let (modid, declared) = match meta {
        Some(m) if m.modid.is_some() => (m.modid, m.version),
        _ => {
            let info = read("mcmod.info")
                .as_deref()
                .and_then(parse_mcmod_info)
                .filter(|i| !i.modid.is_empty())?;
            let version = (!info.version.is_empty()).then_some(info.version);
            (Some(info.modid), version)
        }
    };
    let version = match declared {
        Some(v) if v.contains("${") => read("META-INF/MANIFEST.MF")
            .as_deref()
            .and_then(manifest_implementation_version)
            .or_else(|| listed_version.map(str::to_string)),
        Some(v) => Some(v),
        None => listed_version.map(str::to_string),
    };
    Some(EmbeddedMod {
        modid: modid?,
        version,
        loader: loader.map(str::to_string),
    })
}

/// Every loader a jar serves, from its own marker and the loaders its
/// jar-in-jar reaches. A Forge or NeoForge root is that loader whatever it
/// nests. A Fabric root, or one with no marker at all, that also lists
/// jar-in-jar is one jar for several loaders: Fabric loads the root, and
/// Forge and NeoForge load the nested builds the metadata names, without any
/// helper (More Enchantment Info ships this way).
fn served_loaders(root: Option<&str>, jarjar_loaders: &[String]) -> Vec<String> {
    if matches!(root, Some("forge" | "neoforge")) {
        return root.map(str::to_string).into_iter().collect();
    }
    let mut out: Vec<String> = root.map(str::to_string).into_iter().collect();
    for l in jarjar_loaders {
        if !out.contains(l) {
            out.push(l.clone());
        }
    }
    out
}

/// Reconcile a scan into the registry, in one transaction. Pure (no I/O beyond
/// the connection); idempotent; never clobbers authored rows.
pub fn write_scan(conn: &Connection, scan: &ScanData, now: &str) -> Result<HarvestReport> {
    // sha1 -> modid, so curator conflict targets (selectors) can be expressed
    let modid_by_sha: HashMap<&str, &str> = scan
        .jars
        .iter()
        .filter_map(|j| j.modid.as_deref().map(|m| (j.sha1.as_str(), m)))
        .collect();

    // The derived layers are purely rebuildable: wipe the package index and the
    // inferred + Modrinth edges up front, then re-derive from this scan. jar-meta
    // edges are cleared per artifact as each is re-derived below (so a jar no
    // longer cached keeps its edges); authored/curator relations are a different
    // source and untouched.
    conn.execute("DELETE FROM mod_package", [])?;
    if scan.modrinth_leg_ok {
        conn.execute(
            "DELETE FROM relation WHERE source IN ('inferred', 'modrinth')",
            [],
        )?;
    } else {
        // the Modrinth identity leg did not answer this run: rewrite only the
        // locally-derived layer and keep the last good modrinth relations --
        // upstream weather must not erase derived state
        tracing::warn!("modrinth leg degraded; keeping last good modrinth relations");
        conn.execute("DELETE FROM relation WHERE source = 'inferred'", [])?;
    }

    // What a GitHub pin names, recorded before anything else reads it: the
    // resolve goes from the pin to these bytes, and a jar row without it is a
    // mod the pack can no longer find.
    for p in &scan.github {
        upsert::set_github_asset(conn, &p.repo, &p.tag, &p.asset, &p.sha1, p.size, now)?;
    }

    let mut sides_derived = 0i64;
    let mut match_policies_derived = 0i64;
    let mut non_mod_jars = 0i64;
    let mut modrinth_deps_written = 0i64;
    let mut bridges_written = 0i64;
    let mut declared_deps_written = 0i64;
    // (from_mod_id, jar) for jars carrying references, resolved to edges in a
    // second pass once every jar's packages are in the index.
    let mut derivations: Vec<(i64, i64, &JarSeed)> = Vec::new();

    // external Modrinth deps deferred past jar registration (the hybrid case)
    let mut external_deps: Vec<(i64, i64, RelKind, Option<Severity>, String)> = Vec::new();
    let mut no_identity = 0usize;
    for jar in &scan.jars {
        // Per-jar classification, keyed by content hash -- recorded for every
        // scanned jar BEFORE the identity gate: a bare coremod/library jar has
        // no mod row, yet the resolve report still needs its kind.
        // What was read out of it, identified or not (#123). The unidentified
        // ones are exactly the population whose names are otherwise lost, and
        // this file is already open.
        upsert::set_jar_read(
            conn,
            &jar.sha1,
            &upsert::JarRead {
                modid: jar.modid.as_deref(),
                name: jar.name.as_deref(),
                version: jar.version.as_deref(),
                loaders: &jar.loaders,
                mc: &jar.mc_versions,
                filename: jar.filename.as_deref(),
            },
        )?;
        if let Some((fingerprint, found)) = scan.curseforge.get(&jar.sha1) {
            upsert::set_curseforge_file(conn, &jar.sha1, *fingerprint, found.as_ref(), now)?;
        }
        if jar.embedded_read
            && let Some(embedded) = &jar.embedded
        {
            upsert::set_artifact_embedded(conn, &jar.sha1, embedded, now)?;
        }
        if let Some(builds) = &jar.builds {
            upsert::set_artifact_builds(conn, &jar.sha1, builds, now)?;
        }
        if let Some(kind) = jar.kind.as_deref() {
            upsert::set_jar_class(
                conn,
                &jar.sha1,
                kind,
                jar.side.as_deref(),
                jar.match_policy.as_deref(),
                jar.side_confidence.as_deref(),
            )?;
            if jar.side.is_some() {
                sides_derived += 1;
            }
            if jar.match_policy.is_some() {
                match_policies_derived += 1;
            }
            if kind != "mod" {
                non_mod_jars += 1;
            }
        }
        let mut aliases: Vec<(&str, &str)> = Vec::new();
        if let Some(m) = jar.modid.as_deref().filter(|s| !s.is_empty()) {
            aliases.push(("modid", m));
        }
        if let Some(p) = jar.project_id.as_deref().filter(|s| !s.is_empty()) {
            aliases.push(("modrinth", p));
        }
        // a jar bundling several mods declares each as a modid alias, so a
        // dependency on any bundled modid resolves to the jar that ships it
        for m in &jar.extra_modids {
            if !m.is_empty() {
                aliases.push(("modid", m.as_str()));
            }
        }
        if aliases.is_empty() {
            no_identity += 1;
            continue;
        }
        let mod_id = upsert::upsert_mod_by_alias(conn, &aliases, now)?;
        upsert::set_mod_meta(
            conn,
            mod_id,
            jar.name.as_deref(),
            jar.slug.as_deref(),
            jar.author.as_deref(),
            now,
        )?;
        // every loader the artifact suits; empty -> 'any' (handled downstream)
        let targets: Vec<&str> = jar.loaders.iter().map(String::as_str).collect();
        let version = jar.version.as_deref().unwrap_or("unknown");
        let mc_versions = if jar.mc_versions.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&jar.mc_versions)?)
        };
        // the artifact this jar is: every edge derived below belongs to it, not to
        // the mod, so a second version of the same mod cannot lend it its deps (#48)
        let mod_version_id = upsert::upsert_mod_version(
            conn,
            mod_id,
            version,
            &targets,
            &jar.sha1,
            jar.size_bytes,
            jar.filename.as_deref(),
            mc_versions.as_deref(),
            now,
        )?;
        // after the row exists: record its Modrinth version id (by sha1)
        upsert::set_mod_version_modrinth(conn, &jar.sha1, jar.modrinth_version_id.as_deref(), now)?;
        // group the file under the release for its (version, channel)
        let channel = jar.channel.as_deref().unwrap_or("unknown");
        upsert::set_harvested_release(conn, &jar.sha1, mod_id, version, channel, now)?;
        // A Modrinth mod's deps come from version.dependencies (below), which is
        // authoritative -- but only when Modrinth actually declares some. An empty
        // upstream list is more likely unfilled than a genuine "no dependencies",
        // so it does NOT suppress the jar's own declaration or the bytecode: we
        // never want a Modrinth mod to end up with zero edges just because its
        // Modrinth page is bare.
        let is_modrinth = jar.project_id.is_some() && !jar.modrinth_deps.is_empty();
        // A modern loader manifest is loader-enforced: a genuinely hard dep MUST
        // be declared there, so for such a jar the manifest is the authoritative
        // dependency source and bytecode inference adds only noise (the per-mod
        // best-source cascade). 1.12-era mcmod.info stays the legacy tier where
        // the bytecode fallback is still needed.
        let has_manifest_deps = !jar.declared_deps.is_empty();

        // Re-derive this artifact's jar-meta edges from scratch: drop the ones a
        // previous harvest wrote -- possibly under an older, buggier dependency
        // parse -- before writing the current ones, so a stale malformed target
        // (a comma-joined list, a human-readable phrase) does not linger beside the
        // clean one (#10). Scoped to this artifact, so jar-meta edges of jars no
        // longer in the cache are left alone.
        conn.execute(
            "DELETE FROM relation WHERE from_mod_version_id = ?1 AND source = 'jar-meta'",
            [mod_version_id],
        )?;

        // What this artifact provides and what its required mixins demand (#145).
        // Only written when the jar's bytes were actually read: an empty list
        // from a Modrinth-only mod would otherwise be stored as "provides
        // nothing", which is a lie the check would act on.
        if !jar.class_names.is_empty() {
            upsert::set_class_digest(conn, mod_version_id, &jar.class_names)?;
        }
        if !jar.class_names.is_empty() {
            upsert::set_mixin_needs(conn, mod_version_id, &jar.mixin_needs)?;
        }

        // What the jar demands of the loader build (#164). Written only for a
        // jar this pass actually opened: recording "declares nothing" for one
        // it never read would answer the check with a jar it has not seen.
        if let Some(reqs) = &jar.loader_reqs {
            upsert::set_artifact_loader_reqs(conn, &jar.sha1, reqs, now)?;
        }

        // Declared deps (author-written) go in for a non-authoritative-Modrinth
        // jar: mcmod.info modids for 1.12.2, plus typed + version-ranged deps from
        // modern metadata.
        if !is_modrinth {
            // Manifest deps first: the relation dedupe key ignores confidence,
            // so when a dual-metadata jar declares the same target in both its
            // manifest and its mcmod.info, the first write occupies the slot --
            // and the loader-enforced manifest is the one that should.
            for (target, kind, severity, range) in &jar.declared_deps {
                if upsert::upsert_relation_ranked(
                    conn,
                    mod_id,
                    Some(mod_version_id),
                    target,
                    range.as_deref(),
                    *kind,
                    *severity,
                    Source::JarMeta,
                    MANIFEST_DEP_RANK,
                    now,
                )? {
                    declared_deps_written += 1;
                }
            }
            for dep in &jar.requires {
                upsert::upsert_relation(
                    conn,
                    mod_id,
                    Some(mod_version_id),
                    dep,
                    None,
                    RelKind::Requires,
                    None,
                    Source::JarMeta,
                    now,
                )?;
            }
        }

        // bytecode-derived facts: this jar's owned packages into the index
        // (the classification went to jar_class above); its references are
        // resolved to edges after the loop.
        let owned: Vec<&str> = jar.owned_packages.iter().map(String::as_str).collect();
        upsert::set_mod_packages(conn, mod_id, &owned)?;

        // Emit Modrinth's curated deps whenever the jar is Modrinth-identified.
        // A project-keyed dep targets the `modrinth:<project_id>` selector
        // namespace, with the exact pinned version_id (when pinned) in the
        // version slot rather than a Maven range. An EXTERNAL dep (no target
        // project, a bare file name -- the hybrid case) resolves through the
        // mirror's own knowledge: an artifact by that exact filename, else a
        // modid guessed from the stem; unresolved it lands in the
        // `external:<file_name>` namespace so the resolver reports it as an
        // out-of-ecosystem dependency instead of a resolver bug.
        // A bridge carries another loader's artifacts at runtime; the resolver
        // reads that as the `loader:<name>` capability, and the shipped bridge
        // table is where the fact comes from. Emitted per artifact, like every
        // other harvested edge, so it dies with the jar rather than lingering.
        if let Some(pid) = jar.project_id.as_deref()
            && let Some(carried) = queries::bridged_loader_for_project(conn, pid)?
            && upsert::upsert_relation(
                conn,
                mod_id,
                Some(mod_version_id),
                &format!("loader:{carried}"),
                None,
                RelKind::Provides,
                None,
                Source::Harvested,
                now,
            )?
        {
            bridges_written += 1;
        }

        // Classpath runtime languages (scala/kotlin). Not a mod and never a
        // package edge (STOP_PREFIXES), but a modern-fork loader ships no
        // Scala/Kotlin, so a jar referencing one crashes at classload unless a
        // provider is in the pack. Emitted as a `runtime:<lang>` capability --
        // provides from the runtime carrier (Scalar), requires from every mod
        // that needs it -- so the resolver's existing capability-satisfaction
        // pass reports the gap. Ungated: it applies to cache and Modrinth jars
        // alike, and Modrinth's curated deps never model a JVM-runtime need.
        for rt in &jar.provides_runtime {
            upsert::upsert_relation(
                conn,
                mod_id,
                Some(mod_version_id),
                &format!("runtime:{rt}"),
                None,
                RelKind::Provides,
                None,
                Source::Inferred,
                now,
            )?;
        }
        for rt in &jar.needs_runtime {
            upsert::upsert_relation(
                conn,
                mod_id,
                Some(mod_version_id),
                &format!("runtime:{rt}"),
                None,
                RelKind::Requires,
                None,
                Source::Inferred,
                now,
            )?;
        }

        // The mods the jar embeds, each provided by this artifact at the
        // version embedded, which rides in the version slot so a requirer's
        // window can be checked against it. Ungated like the runtime edges: a
        // Modrinth mod's curated dependencies say nothing about what its jar
        // carries. A nested build of the jar's own mod (one jar, several
        // loaders) is the jar itself, not something it provides.
        for e in jar.embedded.iter().flatten() {
            let own = jar.modid.as_deref() == Some(e.modid.as_str())
                || jar.extra_modids.iter().any(|m| m == &e.modid);
            if own {
                continue;
            }
            upsert::upsert_relation(
                conn,
                mod_id,
                Some(mod_version_id),
                &e.modid,
                e.version.as_deref(),
                RelKind::Provides,
                None,
                Source::JarMeta,
                now,
            )?;
        }

        if let Some(pid) = jar.project_id.as_deref() {
            for dep in &jar.modrinth_deps {
                let Some((kind, severity)) = modrinth_rel_kind(&dep.dep_type) else {
                    continue;
                };
                let (target, range) = match (&dep.project_id, &dep.file_name) {
                    (Some(dep_pid), _) => {
                        if dep_pid == pid {
                            continue; // a project never depends on itself
                        }
                        (format!("modrinth:{dep_pid}"), dep.version_id.as_deref())
                    }
                    (None, Some(fname)) => {
                        // resolved after the loop: the filename bridge needs
                        // every jar registered first
                        external_deps.push((mod_id, mod_version_id, kind, severity, fname.clone()));
                        continue;
                    }
                    (None, None) => continue, // nothing to key the target on
                };
                if upsert::upsert_relation(
                    conn,
                    mod_id,
                    Some(mod_version_id),
                    &target,
                    range,
                    kind,
                    severity,
                    Source::Modrinth,
                    now,
                )? {
                    modrinth_deps_written += 1;
                }
            }
        }

        if !is_modrinth
            && !has_manifest_deps
            && (!jar.hard_refs.is_empty() || !jar.optional_refs.is_empty())
        {
            derivations.push((mod_id, mod_version_id, jar));
        }
    }

    // Second pass: resolve each referenced package prefix to its owning mod and
    // record an inferred edge. A prefix with no single owner (unknown or shaded)
    // is skipped; a hard edge to a target suppresses a competing optional one.
    let mut inferred_requires = 0i64;
    let mut inferred_optional = 0i64;
    // Hard pass first, keyed by artifact. This used to accumulate across all of a
    // mod's jars so that a hard reference in one artifact suppressed a soft one in
    // another -- a workaround for edges being mod-level, where two artifacts'
    // contradictory rows landed on the same node. Now that an edge names the jar it
    // came from (#48) each artifact simply states its own facts: a jar's own hard
    // reference suppresses its own soft one, and nothing leaks between builds.
    let mut hard_by_artifact: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut opt_by_artifact: HashMap<i64, HashSet<String>> = HashMap::new();
    for (from_mod_id, mod_version_id, jar) in &derivations {
        for prefix in &jar.hard_refs {
            let Some(target) = resolve_edge_target(conn, prefix, *from_mod_id)? else {
                continue;
            };
            // A bytecode reference to an optional-integration host (item viewer,
            // probe) is a dormant plugin hook, not a hard dependency -- record it
            // optional so it never reports missing. A genuine requirement is declared
            // in the mod's metadata, whose higher-confidence edge wins over this one.
            if is_integration_host(&target) {
                if opt_by_artifact
                    .entry(*mod_version_id)
                    .or_default()
                    .insert(target.clone())
                    && upsert::upsert_relation(
                        conn,
                        *from_mod_id,
                        Some(*mod_version_id),
                        &target,
                        None,
                        RelKind::OptionalDep,
                        None,
                        Source::Inferred,
                        now,
                    )?
                {
                    inferred_optional += 1;
                }
            } else if hard_by_artifact
                .entry(*mod_version_id)
                .or_default()
                .insert(target.clone())
                && upsert::upsert_relation(
                    conn,
                    *from_mod_id,
                    Some(*mod_version_id),
                    &target,
                    None,
                    RelKind::Requires,
                    None,
                    Source::Inferred,
                    now,
                )?
            {
                inferred_requires += 1;
            }
        }
    }
    // Optional pass: skip any target this same artifact already references hard.
    for (from_mod_id, mod_version_id, jar) in &derivations {
        for prefix in &jar.optional_refs {
            if let Some(target) = resolve_edge_target(conn, prefix, *from_mod_id)?
                && !hard_by_artifact
                    .get(mod_version_id)
                    .is_some_and(|h| h.contains(&target))
                && opt_by_artifact
                    .entry(*mod_version_id)
                    .or_default()
                    .insert(target.clone())
                && upsert::upsert_relation(
                    conn,
                    *from_mod_id,
                    Some(*mod_version_id),
                    &target,
                    None,
                    RelKind::OptionalDep,
                    None,
                    Source::Inferred,
                    now,
                )?
            {
                inferred_optional += 1;
            }
        }
    }

    for pack in &scan.packs {
        upsert::upsert_pack(conn, &pack.pack_id, now)?;
        let build = upsert::upsert_pack_build(
            conn,
            &pack.pack_id,
            &pack.pack_version,
            &pack.mc_version,
            pack.loader_id.as_deref(),
            pack.loader_version.as_deref(),
            pack.java_major,
            pack.fingerprint.as_deref(),
            true,
            now,
        )?;
        for bm in &pack.mods {
            if let Some(mv) = upsert::mod_version_id_for_sha1(conn, &bm.sha1)? {
                upsert::link_build_mod(
                    conn,
                    build,
                    mv,
                    &bm.filename,
                    bm.required,
                    bm.default_enabled,
                )?;
            }
        }
        // Curator conflicts: A's mod_id conflicts with B's modid (and reverse).
        // Left mod-level (no artifact scope): a pack author writing
        // `incompatible_with` is stating that the two mods do not get along, not
        // that one particular build does not -- so it should hold for whatever
        // artifact of the mod a pack ships.
        for (a_sha, b_sha) in &pack.conflicts {
            if let (Some(a_mod), Some(b_modid)) = (
                queries::mod_id_for_sha1(conn, a_sha)?,
                modid_by_sha.get(b_sha.as_str()),
            ) {
                upsert::upsert_relation(
                    conn,
                    a_mod,
                    None,
                    b_modid,
                    None,
                    RelKind::Conflicts,
                    // a curator writing `incompatible_with` means the hard one
                    Some(Severity::Hard),
                    Source::Curator,
                    now,
                )?;
            }
            if let (Some(b_mod), Some(a_modid)) = (
                queries::mod_id_for_sha1(conn, b_sha)?,
                modid_by_sha.get(a_sha.as_str()),
            ) {
                upsert::upsert_relation(
                    conn,
                    b_mod,
                    None,
                    a_modid,
                    None,
                    RelKind::Conflicts,
                    // a curator writing `incompatible_with` means the hard one
                    Some(Severity::Hard),
                    Source::Curator,
                    now,
                )?;
            }
        }
    }

    // Reconcile a mod split across identities that no single artifact bridges: a
    // Modrinth-identified mod whose slug equals another mod's forge modid is the same
    // mod (AutoRegLib re-hosted under modid `autoreglib`, its Modrinth twin carrying
    // slug `autoreglib`, on different jars). Fold the pair so a `modrinth:<project>`
    // dependency and a modid placement resolve to one mod. Which row survives does
    // not matter -- both identities land on it either way. DB-only, no egress.
    let split_pairs: Vec<(i64, i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT a.mod_id, b.id, b.slug
             FROM mods b
             JOIN mod_alias mr ON mr.mod_id = b.id AND mr.source = 'modrinth'
             JOIN mod_alias a ON a.source = 'modid' AND a.external_key = b.slug COLLATE NOCASE
             WHERE b.slug IS NOT NULL AND b.slug != '' AND a.mod_id != b.id",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut consumed: HashSet<i64> = HashSet::new();
    let mut identities_reconciled = 0i64;
    for (modid_mod, project_mod, slug) in split_pairs {
        if consumed.contains(&modid_mod) || consumed.contains(&project_mod) {
            continue;
        }
        let survivor = upsert::merge_collided_mods(conn, &[modid_mod, project_mod], now)?;
        let loser = if survivor == modid_mod {
            project_mod
        } else {
            modid_mod
        };
        let folded = conn
            .query_row("SELECT 1 FROM mods WHERE id = ?1", params![loser], |_| {
                Ok(())
            })
            .optional()?
            .is_none();
        if folded {
            consumed.insert(loser);
            identities_reconciled += 1;
            // audit trail: a slug==modid fold is a heuristic bridge, so name the
            // rows folded and the slug that matched, in case a coincidental match
            // ever unions two genuinely distinct mods.
            tracing::info!(
                slug = %slug,
                modid_mod,
                project_mod,
                survivor,
                "reconciled a slug-matched identity split"
            );
        }
    }

    // Link a self-hosted provider to the Modrinth project a dependency names. A
    // `modrinth:<project>` edge (from a Modrinth mod's declared deps) resolves only
    // against a mod carrying that project alias -- but the provider may be a jar the
    // mirror re-hosts under its forge modid, unlinked to the project (its repackaged
    // bytes are not on Modrinth by sha, so the hash lookup never tied them). Modrinth
    // identity has priority: a project some mod already owns is left alone. Otherwise
    // a mod whose modid matches the project slug is the same mod re-hosted, so attach
    // the project alias to it and the edge resolves.
    let mut modrinth_selfhost_links = 0i64;
    for (dep_pid, slug) in &scan.dep_project_slugs {
        if queries::mod_id_for_alias(conn, "modrinth", dep_pid)?.is_some() {
            continue;
        }
        if let Some(mod_id) = queries::mod_id_for_selector(conn, slug)? {
            let inserted = conn.execute(
                "INSERT INTO mod_alias (mod_id, source, external_key)
                 VALUES (?1, 'modrinth', ?2)
                 ON CONFLICT(source, external_key) DO NOTHING",
                params![mod_id, dep_pid],
            )?;
            modrinth_selfhost_links += inserted as i64;
        }
    }
    // Kept for the resolve, which has no network: a dependency on a project the
    // pack only carries embedded is matched to it through this slug.
    upsert::set_modrinth_dep_slugs(conn, &scan.dep_project_slugs, now)?;

    // External Modrinth deps (the hybrid case) resolve once every jar is
    // registered: the filename bridge needs the full artifact table, and the
    // identity folds above may have just settled the selector it lands on.
    for (from_mod, from_mv, kind, severity, fname) in &external_deps {
        let target =
            external_dep_selector(conn, fname)?.unwrap_or_else(|| format!("external:{fname}"));
        if upsert::upsert_relation(
            conn,
            *from_mod,
            Some(*from_mv),
            &target,
            None,
            *kind,
            *severity,
            Source::Modrinth,
            now,
        )? {
            modrinth_deps_written += 1;
        }
    }

    // Environment flags, applied per project through the alias -- after the
    // link/reconcile steps above so a self-hosted provider that just acquired
    // the project alias gets its flags in the same run.
    for (pid, (client, server)) in &scan.project_envs {
        if let Some(mod_id) = queries::mod_id_for_alias(conn, "modrinth", pid)? {
            upsert::set_mod_env_flags(
                conn,
                mod_id,
                (!client.is_empty()).then_some(client.as_str()),
                (!server.is_empty()).then_some(server.as_str()),
                now,
            )?;
        }
    }

    // drop the provisional 'unknown' releases left empty once files moved to
    // their channel / content-signature release
    upsert::prune_empty_releases(conn)?;

    let s = queries::stats(conn)?;
    Ok(HarvestReport {
        jars_scanned: scan.jars.len(),
        jars_no_identity: no_identity,
        mods: s.mods,
        mod_versions: s.mod_versions,
        relations: s.relations,
        packs: scan.packs.len(),
        builds: s.builds,
        inferred_requires,
        inferred_optional,
        sides_derived,
        match_policies_derived,
        non_mod_jars,
        modrinth_deps: modrinth_deps_written,
        declared_deps: declared_deps_written,
        modrinth_modids_learned: scan.modrinth_modids_learned,
        modrinth_selfhost_links,
        identities_reconciled,
        loader_bridges: bridges_written,
    })
}

/// Whether a pinned file has to be fetched to be read, and where from.
///
/// Four reasons not to, and only one of them is about us having the bytes
/// already. A file with no published sha1 cannot be checked against what a
/// launcher will verify, and a file with no download url is one whose author
/// turned third-party distribution off: fetching it anyway would be taking a
/// copy they refused, so it stays unidentified instead.
fn needs_reading(
    info: &FileInfo,
    cache_shas: &HashSet<String>,
    already_read: &HashSet<String>,
) -> Option<(String, String)> {
    let sha1 = info.sha1.clone()?;
    if cache_shas.contains(&sha1) || already_read.contains(&sha1) {
        return None;
    }
    let url = info.download_url.clone()?;
    Some((sha1, url))
}

/// A jar fetched from the publisher a pack pins it from, and what has to be
/// recorded so the resolve can get back from the pin to these bytes.
struct Borrowed {
    sha1: String,
    bytes: Vec<u8>,
    pin: BorrowedPin,
}

enum BorrowedPin {
    /// The file the API described, hash and all.
    CurseForge(Box<FileInfo>),
    /// The three fields the pin names. Nothing else is known about it: GitHub
    /// publishes no hash for a release asset, so the fetch is what settles it.
    Github {
        repo: String,
        tag: String,
        asset: String,
    },
}

/// Every pin across every pack config that names a publisher rather than us.
///
/// Configs rather than built manifests: a pin that has just been edited is
/// exactly the one the next build will be checked against, and waiting for a
/// build to learn it would mean the first build after every repin is wrong --
/// and a pack that has never been built has no manifest to learn it from at
/// all, so its first build would be checked against mods nothing had read.
#[derive(Default)]
struct PublisherPins {
    curseforge: HashSet<(i64, i64)>,
    github: HashSet<(String, String, String)>,
    /// `version_id -> (project_id, the filename the pack installs it under)`.
    modrinth: HashMap<String, (String, String)>,
}

async fn publisher_pins(storage: &Storage) -> PublisherPins {
    let mut pins = PublisherPins::default();
    let packs = match storage.list_authoring_packs().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "listing packs for publisher pins failed");
            return pins;
        }
    };
    for pid in packs {
        let Ok(cfg) = storage.load_pack_config(&pid).await else {
            continue; // a pack with no config yet
        };
        for m in &cfg.mods {
            match &m.source {
                crate::domain::SourceDecl::CurseForge {
                    project_id,
                    file_id,
                } => {
                    pins.curseforge.insert((*project_id, *file_id));
                }
                crate::domain::SourceDecl::Github { repo, tag, asset } => {
                    pins.github
                        .insert((repo.clone(), tag.clone(), asset.clone()));
                }
                crate::domain::SourceDecl::Modrinth {
                    project_id,
                    version_id,
                } => {
                    pins.modrinth
                        .entry(version_id.clone())
                        .or_insert_with(|| (project_id.clone(), m.filename.clone()));
                }
                _ => {}
            }
        }
    }
    pins
}

/// Fetch, once, the jars a pack pins from a publisher rather than from us.
///
/// Such a pin names a file the mirror never holds: the build reads its hash and
/// size from the publisher and the launcher downloads it from there, so no pass
/// over our cache can ever see what it declares. Nothing then knows its modid,
/// which means every dependency keyed on that modid goes unmet and the mod
/// itself never appears as resolved -- a repin silently blinds the pre-publish
/// check for the mod it moved.
///
/// The bytes are read and dropped. Keeping them would put a copy in a cache
/// that is served wholesale, which is both the thing a repin exists to stop and,
/// for a project whose author has turned third-party distribution off, a
/// redistribution they refused. That case is skipped rather than worked around:
/// no download url means no read, and the mod stays unidentified honestly.
///
/// Gated on a jar being both read and pinned, so it is one fetch per artifact
/// for the life of the mirror rather than one per harvest.
async fn borrowed_jars(
    pins: &PublisherPins,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
    cache_shas: &HashSet<String>,
    already_read: &HashSet<String>,
    github_read: &HashSet<(String, String, String)>,
) -> Vec<Borrowed> {
    let mut out = Vec::new();
    if let Some(cf) = curseforge {
        for &(project_id, file_id) in &pins.curseforge {
            let info = match cf.file(project_id, file_id).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(project_id, file_id, error = %format!("{e:#}"), "curseforge file lookup failed; that pin stays unread");
                    continue;
                }
            };
            let Some((sha1, url)) = needs_reading(&info, cache_shas, already_read) else {
                continue;
            };
            let info = FileInfo {
                sha1: Some(sha1.clone()),
                ..info
            };
            let Some(bytes) = fetch_borrowed(modrinth, &url).await else {
                continue;
            };
            // The hash CurseForge published is what the manifest will tell a
            // launcher to verify against, so bytes that do not match it are not
            // the file this pin names and must not be read as if they were.
            let got = sha1_of(&bytes);
            if got != sha1 {
                tracing::warn!(project_id, file_id, expected = %sha1, got = %got, "borrowed jar hash mismatch; not read");
                continue;
            }
            out.push(Borrowed {
                sha1,
                bytes,
                pin: BorrowedPin::CurseForge(Box::new(info)),
            });
        }
    }

    // A release asset needs no key, so this leg runs whether or not the mirror
    // has one. There is no published hash to check the bytes against either:
    // the URL is the claim, and what comes back is what the launcher will get.
    for pin in &pins.github {
        if github_read.contains(pin) {
            continue;
        }
        let (repo, tag, asset) = pin.clone();
        let Some(url) = super::github::asset_url(&repo, &tag, &asset) else {
            tracing::warn!(
                repo,
                tag,
                asset,
                "github pin is not a release asset; not read"
            );
            continue;
        };
        let Some(bytes) = fetch_borrowed(modrinth, &url).await else {
            continue;
        };
        out.push(Borrowed {
            sha1: sha1_of(&bytes),
            bytes,
            pin: BorrowedPin::Github { repo, tag, asset },
        });
    }

    if !out.is_empty() {
        tracing::info!(jars = out.len(), "read jars pinned from a publisher");
    }
    out
}

async fn fetch_borrowed(modrinth: &Modrinth, url: &str) -> Option<Vec<u8>> {
    match modrinth.fetch_bytes(url).await {
        Ok(b) => Some(b),
        Err(e) => {
            tracing::warn!(url = %url, error = %format!("{e:#}"), "borrowed jar fetch failed");
            None
        }
    }
}

fn sha1_of(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// What the registry already knows, so a scan can skip the work of learning it
/// again. Grouped because each field answers the same question about a
/// different leg, and passing five sets positionally is how one ends up in the
/// wrong slot.
pub struct Known<'a> {
    /// Modrinth projects whose mod already carries a forge modid alias.
    pub modid_projects: &'a HashSet<String>,
    pub project_aliases: &'a HashSet<String>,
    pub envless_project_aliases: &'a HashSet<String>,
    /// Cached jars that still owe CurseForge an identity answer.
    pub awaiting_curseforge: &'a HashSet<String>,
    /// Every sha1 a harvest has opened AND recorded a published file for. A
    /// borrowed jar is fetched until both are true, since either one alone
    /// leaves a pack pointing at something the resolve cannot place.
    pub already_read: &'a HashSet<String>,
    /// GitHub pins whose asset has been read. The same rule in the shape that
    /// side of it comes in: a github pin is keyed by what it names, not by a
    /// hash, because the hash is what reading it is for.
    pub github_read: &'a HashSet<(String, String, String)>,
    /// Modrinth versions whose file a harvest has recorded, as
    /// `version_id -> (sha1, size)`. A pack's Modrinth pin found here goes into
    /// the scan without asking Modrinth which file it is.
    pub modrinth_files: &'a HashMap<String, (String, i64)>,
    /// What each jar a harvest has opened for it embeds, by sha1. A key is a
    /// jar read, an empty list one that embeds nothing.
    pub embedded: &'a HashMap<String, Vec<EmbeddedMod>>,
    /// Jars whose builds a harvest has recorded.
    pub builds: &'a HashSet<String>,
}

/// Scan the storage tree + Modrinth into a [ScanData]. Async (FS reads + one
/// batched Modrinth lookup); does not touch the registry.
pub async fn scan(
    storage: &Storage,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
    known: &Known<'_>,
) -> Result<ScanData> {
    let Known {
        modid_projects: known_modid_projects,
        project_aliases: known_project_aliases,
        envless_project_aliases,
        awaiting_curseforge,
        already_read,
        github_read,
        modrinth_files,
        embedded: known_embedded,
        builds: known_builds,
    } = known;
    let inventory = storage.list_cache_inventory().await.map_err(ae)?;
    let mut size_by_sha: HashMap<String, i64> = inventory
        .iter()
        .map(|e| (e.sha1.clone(), e.size_bytes as i64))
        .collect();
    // jars whose bytes are locally cached (read directly below); a Modrinth-only
    // mod's sha is absent here, which is how the modid-fetch pass finds it.
    let cache_shas: HashSet<String> = inventory.iter().map(|e| e.sha1.clone()).collect();
    let mut all_shas: HashSet<String> = inventory.iter().map(|e| e.sha1.clone()).collect();

    // read mcmod.info + derive jar facts (loader marker, content signature) +
    // scan bytecode (owned packages, references, side) from every cached jar
    // (Modrinth-only mods have no local jar to read)
    // Read + parse every cached jar OFF the async runtime: each is CPU-heavy (one
    // zip open decompressing every .class), so doing it inline would stall a tokio
    // worker and the panel behind it. Paths are resolved up front so the blocking
    // task owns its inputs and borrows nothing async.
    let jar_paths: Vec<(String, std::path::PathBuf)> = inventory
        .iter()
        .filter_map(|e| {
            storage
                .cache_jar_path(&e.sha1[..2], &e.sha1)
                .ok()
                .map(|p| (e.sha1.clone(), p))
        })
        .collect();
    // Jars a pack pins from CurseForge. Their bytes are never ours -- the
    // launcher fetches them from the publisher -- so nothing above sees them,
    // and a mod nobody has read declares no modid, satisfies nobody's
    // dependency and drops out of the resolve. Fetched here to be read and
    // dropped, exactly as the Modrinth leg below does for a re-upload: what is
    // wanted is what the file says about itself, not a copy of it.
    let pins = publisher_pins(storage).await;
    let borrowed = borrowed_jars(
        &pins,
        modrinth,
        curseforge,
        &cache_shas,
        already_read,
        github_read,
    )
    .await;
    // What the pack said this file is, kept for after the read. A pin states
    // the project and the file outright, which is better evidence than asking
    // the fingerprint index whose bytes these are, and it is the only way the
    // row gets written at all: the fingerprint leg is driven off `jar_read`,
    // so a jar being read for the first time is never in the set it asks about,
    // and by the next harvest it is no longer fetched. Two gates computed from
    // one table, consumed in opposite directions, and the file falls between.
    let mut borrowed_pins: HashMap<String, FileInfo> = HashMap::new();
    let mut github_pins: Vec<GithubPin> = Vec::new();
    for b in &borrowed {
        size_by_sha
            .entry(b.sha1.clone())
            .or_insert(b.bytes.len() as i64);
        all_shas.insert(b.sha1.clone());
        match &b.pin {
            BorrowedPin::CurseForge(info) => {
                borrowed_pins.insert(b.sha1.clone(), (**info).clone());
            }
            BorrowedPin::Github { repo, tag, asset } => github_pins.push(GithubPin {
                repo: repo.clone(),
                tag: tag.clone(),
                asset: asset.clone(),
                sha1: b.sha1.clone(),
                size: b.bytes.len() as u64,
            }),
        }
    }

    let (
        mcmod_by_sha,
        loaders_by_sha,
        bytecode_by_sha,
        modmeta_by_sha,
        extra_modids_by_sha,
        readout_by_sha,
        fingerprint_by_sha,
        mut embedded_by_sha,
        mut builds_by_sha,
    ) = tokio::task::spawn_blocking(move || {
        let mut mcmod: HashMap<String, McModInfo> = HashMap::new();
        let mut loaders: HashMap<String, Vec<String>> = HashMap::new();
        let mut embedded: HashMap<String, Vec<EmbeddedMod>> = HashMap::new();
        let mut builds: HashMap<String, Vec<BuildFacts>> = HashMap::new();
        let mut bc: HashMap<String, bytecode::JarBytecode> = HashMap::new();
        let mut mm: HashMap<String, modmeta::ModMeta> = HashMap::new();
        let mut extra: HashMap<String, Vec<String>> = HashMap::new();
        let mut readouts: HashMap<String, MixinReadout> = HashMap::new();
        // The CurseForge fingerprint is another pass over bytes this loop has
        // already paid to read, so it is taken here rather than by reopening
        // every jar later.
        let mut fingerprints: HashMap<String, u32> = HashMap::new();
        let from_cache = jar_paths
            .into_iter()
            .filter_map(|(sha, path)| std::fs::read(&path).ok().map(|b| (sha, b)));
        let from_publisher = borrowed.into_iter().map(|b| (b.sha1, b.bytes));
        for (sha, bytes) in from_cache.chain(from_publisher) {
            fingerprints.insert(sha.clone(), curseforge::fingerprint(&bytes));
            let r = read_jar(&bytes);
            readouts.insert(
                sha.clone(),
                (
                    r.class_names,
                    r.required_mixins
                        .into_iter()
                        .flat_map(|c| c.needs.into_iter().map(move |n| (c.config.clone(), n)))
                        .collect(),
                ),
            );
            loaders.insert(sha.clone(), r.loaders);
            embedded.insert(sha.clone(), r.embedded);
            builds.insert(sha.clone(), r.builds);
            bc.insert(sha.clone(), r.bytecode);
            mm.insert(sha.clone(), r.modmeta);
            if r.mcmod_modids.len() > 1 {
                extra.insert(sha.clone(), r.mcmod_modids);
            }
            if let Some(info) = r.mcmod {
                mcmod.insert(sha.clone(), info);
            }
        }
        (
            mcmod,
            loaders,
            bc,
            mm,
            extra,
            readouts,
            fingerprints,
            embedded,
            builds,
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("jar scan task: {e}"))?;

    // published builds + curator conflicts, per pack
    let mut packs = Vec::new();
    let mut filename_by_sha: HashMap<String, String> = HashMap::new();
    // Modrinth-source mods a pack declares (project_id, version_id), keyed by sha:
    // from each published build, then from each config. A repackaged jar whose
    // sha Modrinth does not recognize would otherwise get no project identity
    // from the sha1 lookup, leaving the pack's own Modrinth mod
    // (better-advancements, customskinloader) unresolved; the pin names the
    // project directly, so register from it.
    let mut pinned_modrinth_by_sha: HashMap<String, (String, String)> = HashMap::new();
    for pid in storage.list_authoring_packs().await.map_err(ae)? {
        let Ok(manifest) = storage.load_latest_manifest(&pid).await else {
            continue; // unbuilt pack -> no published build to record
        };
        let mut mods = Vec::new();
        let mut sha_by_filename: HashMap<String, String> = HashMap::new();
        for m in &manifest.mods {
            all_shas.insert(m.sha1.clone());
            size_by_sha
                .entry(m.sha1.clone())
                .or_insert(m.size_bytes as i64);
            filename_by_sha
                .entry(m.sha1.clone())
                .or_insert_with(|| m.filename.clone());
            sha_by_filename.insert(m.filename.clone(), m.sha1.clone());
            mods.push(BuildModSeed {
                sha1: m.sha1.clone(),
                filename: m.filename.clone(),
                required: m.required,
                default_enabled: m.default_enabled,
            });
            if let crate::domain::manifest::Source::Modrinth {
                project_id,
                version_id,
            } = &m.source
            {
                pinned_modrinth_by_sha
                    .entry(m.sha1.clone())
                    .or_insert_with(|| (project_id.clone(), version_id.clone()));
            }
        }
        // conflicts come from each mod's published display.incompatible_with
        // (set per-mod in the config now, not a curator table). sha_by_filename is
        // complete from the loop above, so a target naming a later mod resolves.
        let mut conflicts = Vec::new();
        for m in &manifest.mods {
            let Some(disp) = &m.display else { continue };
            for b_fname in &disp.incompatible_with {
                if let Some(b_sha) = sha_by_filename.get(b_fname) {
                    conflicts.push((m.sha1.clone(), b_sha.clone()));
                }
            }
        }
        packs.push(PackSeed {
            pack_id: pid,
            pack_version: manifest.pack_version.clone(),
            mc_version: manifest.minecraft.version.clone(),
            loader_id: Some(manifest.loader.name.clone()),
            loader_version: Some(manifest.loader.version.clone()),
            java_major: Some(manifest.java.major as i64),
            fingerprint: manifest.fingerprint.clone(),
            mods,
            conflicts,
        });
    }

    // Every Modrinth pin a config declares, built or not. A pack's first build
    // is checked against its mods before any manifest names them, and a pin
    // nobody has read has no modid, so each dependency keyed on that modid reads
    // as missing although the pack ships it. Put into every scan rather than
    // once: the Modrinth relation layer is rebuilt from the scanned jars each
    // run, so a pin read once and then dropped would lose its dependencies on
    // the next harvest. Modrinth is asked only for versions whose file no
    // harvest has recorded yet.
    let unrecorded: Vec<String> = pins
        .modrinth
        .keys()
        .filter(|v| !modrinth_files.contains_key(*v))
        .cloned()
        .collect();
    let pinned_versions = if unrecorded.is_empty() {
        HashMap::new()
    } else {
        match modrinth.versions_by_ids(&unrecorded).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(pins = unrecorded.len(), error = %e, "modrinth pin lookup failed; those pins stay unread this run");
                HashMap::new()
            }
        }
    };
    for (version_id, (project_id, filename)) in &pins.modrinth {
        let file = modrinth_files.get(version_id).cloned().or_else(|| {
            pinned_versions
                .get(version_id)
                .and_then(|v| v.primary_file())
                .map(|f| (f.hashes.sha1.clone(), f.size as i64))
        });
        let Some((sha1, size)) = file else {
            continue;
        };
        all_shas.insert(sha1.clone());
        size_by_sha.entry(sha1.clone()).or_insert(size);
        filename_by_sha
            .entry(sha1.clone())
            .or_insert_with(|| filename.clone());
        pinned_modrinth_by_sha
            .entry(sha1)
            .or_insert_with(|| (project_id.clone(), version_id.clone()));
    }

    // one batched identity lookup over every sha1 we know
    let sha_vec: Vec<String> = all_shas.iter().cloned().collect();
    let (modrinth_by_sha, modrinth_leg_ok) = match modrinth.version_files_by_sha1(&sha_vec).await {
        Ok(m) if m.is_empty() && !sha_vec.is_empty() => {
            // a degraded upstream can answer 200 with nothing matched; on a
            // mirror that has ever matched anything, believing that would
            // wipe the modrinth relation layer until the next healthy run
            tracing::warn!(
                hashes = sha_vec.len(),
                "modrinth sha lookup returned no matches; treating the leg as degraded"
            );
            (m, false)
        }
        Ok(m) => (m, true),
        Err(e) => {
            tracing::warn!(error = %e, "modrinth lookup failed; harvesting jar-meta only");
            (HashMap::new(), false)
        }
    };

    // The second identity leg. Only the jars that still owe an answer are put
    // to it: a match is about bytes that cannot change, so it is asked once and
    // kept, and asking again would send the fingerprint of a jar this mirror
    // holds to a third party for nothing. Skipped entirely with no key, and a
    // failure degrades to an empty map the way the Modrinth leg does.
    let mut curseforge_answers: HashMap<String, (u32, Option<curseforge::Match>)> = HashMap::new();
    for (sha, info) in &borrowed_pins {
        let Some(fp) = fingerprint_by_sha.get(sha) else {
            continue; // the read failed, so there is nothing to attach it to
        };
        curseforge_answers.insert(
            sha.clone(),
            (
                *fp,
                Some(curseforge::Match {
                    project_id: info.project_id,
                    file_id: info.file_id,
                    display_name: info.display_name.clone(),
                    file_name: info.file_name.clone(),
                    download_url: info.download_url.clone(),
                    game_versions: Vec::new(),
                }),
            ),
        );
    }
    if let Some(cf) = curseforge {
        let asking: Vec<(String, u32)> = fingerprint_by_sha
            .iter()
            .filter(|(sha, _)| awaiting_curseforge.contains(sha.as_str()))
            .map(|(sha, fp)| (sha.clone(), *fp))
            .collect();
        if !asking.is_empty() {
            let fps: Vec<u32> = asking.iter().map(|(_, fp)| *fp).collect();
            match cf.files_by_fingerprint(&fps).await {
                Ok(found) => {
                    for (sha, fp) in asking {
                        curseforge_answers.insert(sha, (fp, found.get(&fp).cloned()));
                    }
                }
                Err(e) => {
                    // nothing is recorded on a failed call: an empty answer
                    // written as "published nowhere" would be a lie that sticks
                    tracing::warn!(error = %e, "curseforge lookup failed; leaving those jars unasked");
                }
            }
        }
    }

    // enrich metadata for Modrinth-identified jars: one batched project lookup
    // (title, slug, team, environment flags), then one batched team lookup for
    // the owner username. Both degrade to empty on failure -- jar-meta still
    // fills name/author where present, identity harvest is unaffected.
    //
    // The project batch covers EVERY identified project: only the project
    // object carries the client_side/server_side environment flags, and those
    // are the priority-1 side source for classification. Egress note: the ids
    // sent here already reached Modrinth in the sha1 lookup above, so no new
    // information leaves the machine. The team (author) lookup keeps the
    // narrow privacy gate: only projects whose jar-meta lacks a name or author.
    let needs_enrich = |sha: &str| match mcmod_by_sha.get(sha) {
        Some(i) => i.name.trim().is_empty() || i.authors.is_empty(),
        None => true,
    };
    let enrich_projects: HashSet<String> = modrinth_by_sha
        .iter()
        .filter(|(sha, _)| needs_enrich(sha))
        .map(|(_, v)| v.project_id.clone())
        .collect();
    let project_ids: Vec<String> = modrinth_by_sha
        .values()
        .map(|v| v.project_id.clone())
        .chain(pinned_modrinth_by_sha.values().map(|(p, _)| p.clone()))
        // aliased projects still missing env flags (an alias the self-host slug
        // bridge attached after the fact, or rows predating the env columns)
        .chain(envless_project_aliases.iter().cloned())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let projects = match modrinth.projects_by_ids(&project_ids).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "modrinth project lookup failed; names/slugs from jar-meta only");
            HashMap::new()
        }
    };

    // Dependency-target projects whose slug write_scan matches against a self-hosted
    // modid, to link a `modrinth:<project>` dependency to a provider the mirror
    // re-hosts. Skip a project some mod already owns -- a linked or Modrinth-native
    // one needs no lookup, so this shrinks to nothing once a mirror is warm. Kept
    // out of the enrichment batch above so it never amplifies the team lookup.
    let dep_projects: Vec<String> = modrinth_by_sha
        .values()
        .flat_map(|v| &v.dependencies)
        .filter_map(|d| d.project_id.clone())
        .filter(|p| !p.is_empty() && !known_project_aliases.contains(p))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let dep_project_objects: HashMap<String, Project> = if dep_projects.is_empty() {
        HashMap::new()
    } else {
        match modrinth.projects_by_ids(&dep_projects).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "modrinth dep-project slug lookup failed; self-host links skipped");
                HashMap::new()
            }
        }
    };
    let dep_project_slugs: HashMap<String, String> = dep_project_objects
        .iter()
        .filter(|(_, p)| !p.slug.is_empty())
        .map(|(pid, p)| (pid.clone(), p.slug.clone()))
        .collect();

    // Environment flags of every project object this scan saw, keyed by project
    // id; write_scan lands them through the alias once identities are settled.
    let mut project_envs: HashMap<String, (String, String)> = HashMap::new();
    for p in projects.values().chain(dep_project_objects.values()) {
        if !p.client_side.is_empty() || !p.server_side.is_empty() {
            project_envs.insert(p.id.clone(), (p.client_side.clone(), p.server_side.clone()));
        }
    }
    let team_ids: Vec<String> = projects
        .values()
        .filter(|p| enrich_projects.contains(&p.id))
        .map(|p| p.team.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let team_owners = match modrinth.team_owners_by_ids(&team_ids).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "modrinth team lookup failed; authors from jar-meta only");
            HashMap::new()
        }
    };

    // Learn the forge modid of a Modrinth re-upload (a mod the pack ships from
    // Modrinth, so its bytes are not in the local cache) by fetching its jar once
    // and reading the modid. Without this, a dependency keyed on that modid (an
    // IC2 addon requiring `ic2`) can never resolve, because the registry knows the
    // re-upload only by its Modrinth project id.
    //
    // The same read says what the jar embeds, and that is per artifact rather
    // than per mod: Ars Nouveau 4.2.4 ships GeckoLib inside it, and a dependency
    // on `geckolib` is met by that copy. So a jar is fetched until both are
    // recorded, once per artifact for the life of the mirror, and the bytes are
    // dropped after the read as they always were.
    let mut learned_modid: HashMap<String, String> = HashMap::new();
    let fetch_targets: Vec<(String, String)> = modrinth_by_sha
        .iter()
        .filter(|(sha, _)| !cache_shas.contains(sha.as_str()))
        .filter(|(sha, _)| !embedded_by_sha.contains_key(sha.as_str()))
        .filter(|(sha, v)| {
            !known_modid_projects.contains(&v.project_id)
                || !known_embedded.contains_key(sha.as_str())
                || !known_builds.contains(sha.as_str())
        })
        .filter_map(|(sha, v)| {
            // the file this sha names, which is the primary one for an ordinary
            // pin and may be another for a jar Modrinth matched by hash
            let file = v
                .files
                .iter()
                .find(|f| f.hashes.sha1.eq_ignore_ascii_case(sha))
                .or_else(|| v.primary_file())?;
            Some((sha.clone(), file.url.clone()))
        })
        .collect();
    let mut modrinth_modids_learned = 0usize;
    for (sha, url) in fetch_targets {
        let bytes = match modrinth.fetch_bytes(&url).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, url = %url, "modrinth jar fetch failed; modid unlearned");
                continue;
            }
        };
        // What is recorded below is recorded for good under this sha, so bytes
        // that are not it (a truncated body, another file) are not read.
        let got = sha1_of(&bytes);
        if !got.eq_ignore_ascii_case(&sha) {
            tracing::warn!(url = %url, expected = %sha, got = %got, "modrinth jar hash mismatch; not read");
            continue;
        }
        let (modid, embedded, builds) = tokio::task::spawn_blocking(move || {
            let r = read_jar(&bytes);
            let modid = r
                .mcmod
                .map(|i| i.modid)
                .filter(|s| !s.is_empty())
                .or(r.modmeta.modid)
                .or(r.bytecode.mod_id);
            (modid, r.embedded, r.builds)
        })
        .await
        .map_err(|e| anyhow::anyhow!("modid read task: {e}"))?;
        let project_lacked_modid = modrinth_by_sha
            .get(&sha)
            .is_some_and(|v| !known_modid_projects.contains(&v.project_id));
        if let Some(modid) = modid {
            if project_lacked_modid {
                modrinth_modids_learned += 1;
            }
            learned_modid.insert(sha.clone(), modid);
        }
        builds_by_sha.insert(sha.clone(), builds);
        embedded_by_sha.insert(sha, embedded);
    }

    let jars = all_shas
        .into_iter()
        .map(|sha| {
            let info = mcmod_by_sha.get(&sha);
            let mrv = modrinth_by_sha.get(&sha);
            let bc = bytecode_by_sha.get(&sha);
            let mm = modmeta_by_sha.get(&sha);
            // Modrinth identity: the sha1 match, else the project the pack
            // itself declares (a repackaged jar Modrinth does not know by hash).
            let project_id = mrv
                .map(|v| v.project_id.clone())
                .or_else(|| pinned_modrinth_by_sha.get(&sha).map(|(p, _)| p.clone()));
            let project = project_id.as_deref().and_then(|p| projects.get(p));
            // name: jar-meta name wins (local: mcmod.info, else the modern
            // declared displayName), else Modrinth title
            let name = info
                .map(|i| i.name.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| mm.and_then(|m| m.display_name.clone()))
                .or_else(|| {
                    project
                        .map(|p| p.title.clone())
                        .filter(|s| !s.trim().is_empty())
                });
            // author: jar-meta authorList wins (local), else the project's team owner
            let author = info
                .map(|i| i.authors.join(", "))
                .filter(|s| !s.trim().is_empty())
                .or_else(|| project.and_then(|p| team_owners.get(&p.team).cloned()));
            // slug is a Modrinth concept; jars carry none
            let slug = project.map(|p| p.slug.clone()).filter(|s| !s.is_empty());
            JarSeed {
                size_bytes: size_by_sha.get(&sha).copied().unwrap_or(0),
                // identity: jar-meta modid wins; else the modern declared modid
                // (mods.toml/fabric.mod.json); else the class-level @Mod annotation
                // modid, so an old Forge jar carrying neither metadata file (Chisel,
                // HatStand) is not identity-less and stays invisible on the mirror.
                modid: info
                    .map(|i| i.modid.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| mm.and_then(|m| m.modid.clone()))
                    .or_else(|| bc.and_then(|b| b.mod_id.clone()))
                    .or_else(|| learned_modid.get(&sha).cloned()),
                extra_modids: extra_modids_by_sha.get(&sha).cloned().unwrap_or_default(),
                version: info
                    .map(|i| i.version.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| mm.and_then(|m| m.version.clone()))
                    .or_else(|| mrv.map(|v| v.version_number.clone())),
                project_id,
                // loader: Modrinth's set wins; else what the jar serves (its own
                // marker, widened by jar-in-jar a Fabric root lists for Forge
                // and NeoForge); else empty (-> 'any' downstream)
                loaders: match mrv.map(|v| v.loaders.clone()).filter(|l| !l.is_empty()) {
                    Some(l) => l,
                    None => loaders_by_sha.get(&sha).cloned().unwrap_or_default(),
                },
                // mc: Modrinth's set wins; else the jar's declared mcversion when
                // it looks like a real version (not a gradle token); else the
                // modern manifest's minecraft dependency lower bound
                mc_versions: match mrv
                    .map(|v| v.game_versions.clone())
                    .filter(|g| !g.is_empty())
                {
                    Some(g) => g,
                    None => info
                        .and_then(|i| clean_mc_version(&i.mcversion))
                        .or_else(|| mm.and_then(|m| m.mc.clone()))
                        .into_iter()
                        .collect(),
                },
                requires: info.map(mcmod_hard_deps).unwrap_or_default(),
                filename: filename_by_sha.get(&sha).cloned(),
                name,
                author,
                slug,
                modrinth_version_id: mrv
                    .map(|v| v.id.clone())
                    .or_else(|| pinned_modrinth_by_sha.get(&sha).map(|(_, v)| v.clone())),
                channel: mrv.and_then(|v| channel_from_version_type(&v.version_type)),
                owned_packages: bc
                    .map(|b| b.owned.iter().cloned().collect())
                    .unwrap_or_default(),
                class_names: readout_by_sha
                    .get(&sha)
                    .map(|(c, _)| c.clone())
                    .unwrap_or_default(),
                mixin_needs: readout_by_sha
                    .get(&sha)
                    .map(|(_, m)| m.clone())
                    .unwrap_or_default(),
                hard_refs: bc
                    .map(|b| b.hard_refs.iter().cloned().collect())
                    .unwrap_or_default(),
                optional_refs: bc
                    .map(|b| b.optional_refs.iter().cloned().collect())
                    .unwrap_or_default(),
                side: bc.and_then(|b| b.side).map(|s| s.as_str().to_string()),
                side_confidence: bc
                    .and_then(|b| b.side_confidence)
                    .map(|c| c.as_str().to_string()),
                match_policy: bc
                    .and_then(|b| b.match_policy)
                    .map(|p| p.as_str().to_string()),
                kind: bc.and_then(|b| b.kind).map(|k| k.as_str().to_string()),
                // Modrinth's declared deps, keeping only those naming a target
                // project (a dependency may carry only a version id -- skip those);
                // a pinned version_id rides along as the exact-version constraint.
                modrinth_deps: mrv
                    .map(|v| {
                        v.dependencies
                            .iter()
                            .filter(|d| d.project_id.is_some() || d.file_name.is_some())
                            .map(|d| ModrinthDepSeed {
                                project_id: d.project_id.clone(),
                                dep_type: d.dependency_type.clone(),
                                version_id: d.version_id.clone(),
                                file_name: d.file_name.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                loader_reqs: mm.map(|m| {
                    m.loader_reqs
                        .iter()
                        .map(|r| (r.loader.clone(), r.range.clone()))
                        .collect()
                }),
                declared_deps: mm
                    .map(|m| {
                        m.deps
                            .iter()
                            .map(|d| (d.modid.clone(), d.kind, d.severity, d.version_range.clone()))
                            .collect()
                    })
                    .unwrap_or_default(),
                needs_runtime: bc
                    .map(|b| b.needs_runtime.iter().cloned().collect())
                    .unwrap_or_default(),
                provides_runtime: bc
                    .map(|b| b.provides_runtime.iter().cloned().collect())
                    .unwrap_or_default(),
                embedded_read: embedded_by_sha.contains_key(&sha),
                embedded: embedded_by_sha
                    .get(&sha)
                    .or_else(|| known_embedded.get(&sha))
                    .cloned(),
                builds: builds_by_sha.remove(&sha),
                sha1: sha,
            }
        })
        .collect();

    Ok(ScanData {
        jars,
        packs,
        curseforge: curseforge_answers,
        github: github_pins,
        modrinth_modids_learned,
        dep_project_slugs,
        project_envs,
        modrinth_leg_ok,
    })
}

/// Full harvest: scan (async) then write (in a blocking transaction).
pub async fn run_harvest(
    storage: &Storage,
    modrinth: &Modrinth,
    curseforge: Option<&CurseForge>,
    registry: Arc<Registry>,
) -> Result<HarvestReport> {
    // Modrinth projects whose mod already carries a forge modid alias -- their jar
    // was read once before, so the scan skips re-fetching it (the one-time cost).
    let reg = registry.clone();
    let asked_before = upsert::now_rfc3339();
    let (
        known_modid_projects,
        known_project_aliases,
        envless_project_aliases,
        awaiting_curseforge,
        already_read,
        github_read,
        modrinth_files,
        embedded,
        known_builds,
    ) = tokio::task::spawn_blocking(move || {
        reg.with_conn(|c| {
            Ok((
                queries::modrinth_projects_with_modid(c)?,
                queries::modrinth_project_aliases(c)?,
                queries::modrinth_aliases_without_env(c)?,
                queries::shas_awaiting_curseforge(c, &asked_before)?,
                queries::shas_read(c)?,
                queries::github_pins_read(c)?,
                queries::modrinth_version_files(c)?,
                queries::artifact_embedded_all(c)?,
                queries::artifact_build_shas(c)?,
            ))
        })
    })
    .await
    .map_err(|e| anyhow::anyhow!("known-modid query task: {e}"))??;
    let awaiting_curseforge: HashSet<String> = awaiting_curseforge.into_iter().collect();
    let already_read: HashSet<String> = already_read.into_iter().collect();
    let github_read: HashSet<(String, String, String)> = github_read.into_iter().collect();
    let scan = scan(
        storage,
        modrinth,
        curseforge,
        &Known {
            modid_projects: &known_modid_projects,
            project_aliases: &known_project_aliases,
            envless_project_aliases: &envless_project_aliases,
            awaiting_curseforge: &awaiting_curseforge,
            already_read: &already_read,
            github_read: &github_read,
            modrinth_files: &modrinth_files,
            embedded: &embedded,
            builds: &known_builds,
        },
    )
    .await?;
    let now = upsert::now_rfc3339();
    let report =
        tokio::task::spawn_blocking(move || registry.with_txn(|c| write_scan(c, &scan, &now)))
            .await
            .map_err(|e| anyhow::anyhow!("harvest write task: {e}"))??;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned(sha1: Option<&str>, url: Option<&str>) -> FileInfo {
        FileInfo {
            project_id: 1,
            file_id: 2,
            display_name: "x".into(),
            file_name: "x.jar".into(),
            size_bytes: 10,
            sha1: sha1.map(str::to_string),
            download_url: url.map(str::to_string),
        }
    }

    // The join a repinned pack depends on: a borrowed jar's pin has to land in
    // curseforge_file, or the resolve looks the pin up, finds nothing and skips
    // the mod. It cannot come from the fingerprint leg, which only asks about
    // jars that already have a jar_read row: on the harvest that first reads a
    // borrowed jar there is no such row, and by the next one the jar is no
    // longer fetched. The pin itself is the evidence.
    #[test]
    fn a_borrowed_jars_pin_is_written_where_the_resolve_looks_for_it() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![jar(
                "sha_cofh",
                "cofhcore",
                Some("4.6.6.1"),
                vec!["forge".into()],
            )],
            packs: vec![],
            curseforge: HashMap::from([(
                "sha_cofh".to_string(),
                (
                    1234u32,
                    Some(curseforge::Match {
                        project_id: 69162,
                        file_id: 2920433,
                        display_name: "CoFHCore 4.6.6.1".into(),
                        file_name: "CoFHCore-1.12.2-4.6.6.1-universal.jar".into(),
                        download_url: Some("https://example.invalid/x.jar".into()),
                        game_versions: vec![],
                    }),
                ),
            )]),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            assert_eq!(
                queries::sha1_for_curseforge_file(c, 69162, 2920433)?,
                Some("sha_cofh".to_string()),
                "the pin resolves back to the bytes it named"
            );
            Ok(())
        })
        .unwrap();
    }

    // The point of the gate: a pin to somebody else's copy is fetched once so
    // the mirror learns what it declares, and never again.
    #[test]
    fn a_pinned_file_is_read_once_and_only_when_it_may_be() {
        let none: HashSet<String> = HashSet::new();
        let held: HashSet<String> = HashSet::from(["abc".to_string()]);

        assert_eq!(
            needs_reading(&pinned(Some("abc"), Some("http://x/x.jar")), &none, &none),
            Some(("abc".to_string(), "http://x/x.jar".to_string())),
            "unknown bytes with a link: read them"
        );
        assert_eq!(
            needs_reading(&pinned(Some("abc"), Some("http://x/x.jar")), &held, &none),
            None,
            "already in the cache, so the ordinary scan reads it"
        );
        assert_eq!(
            needs_reading(&pinned(Some("abc"), Some("http://x/x.jar")), &none, &held),
            None,
            "read and pinned by an earlier harvest: one fetch per artifact, not per run"
        );
        assert_eq!(
            needs_reading(&pinned(Some("abc"), None), &none, &none),
            None,
            "no download url means the author disallows third-party distribution"
        );
        assert_eq!(
            needs_reading(&pinned(None, Some("http://x/x.jar")), &none, &none),
            None,
            "no published sha1 leaves nothing to check the bytes against"
        );
    }

    fn sample() -> ScanData {
        ScanData {
            jars: vec![
                JarSeed {
                    sha1: "sha_a".into(),
                    size_bytes: 100,
                    channel: None,
                    modid: Some("appleskin".into()),
                    extra_modids: vec![],
                    version: Some("2.5".into()),
                    project_id: Some("EsAfb37o".into()),
                    loaders: vec!["forge".into()],
                    mc_versions: vec!["1.12.2".into()],
                    requires: vec![],
                    filename: Some("appleskin.jar".into()),
                    name: Some("AppleSkin".into()),
                    author: Some("squeek502".into()),
                    slug: Some("appleskin".into()),
                    modrinth_version_id: Some("mrv_apple".into()),
                    owned_packages: vec![],
                    class_names: vec![],
                    mixin_needs: vec![],
                    hard_refs: vec![],
                    optional_refs: vec![],
                    side: None,
                    side_confidence: None,
                    match_policy: None,
                    kind: None,
                    modrinth_deps: vec![],
                    declared_deps: vec![],
                    loader_reqs: None,
                    needs_runtime: vec![],
                    provides_runtime: vec![],
                    embedded: None,
                    embedded_read: false,
                    builds: None,
                },
                JarSeed {
                    sha1: "sha_b".into(),
                    size_bytes: 200,
                    channel: None,
                    modid: Some("jei".into()),
                    extra_modids: vec![],
                    version: Some("4.16".into()),
                    project_id: None,
                    loaders: vec!["forge".into()],
                    mc_versions: vec![],
                    requires: vec!["appleskin".into(), "forge".into()], // 'forge' filtered upstream
                    filename: Some("jei.jar".into()),
                    name: None,
                    author: None,
                    slug: None,
                    modrinth_version_id: None,
                    owned_packages: vec![],
                    class_names: vec![],
                    mixin_needs: vec![],
                    hard_refs: vec![],
                    optional_refs: vec![],
                    side: None,
                    side_confidence: None,
                    match_policy: None,
                    kind: None,
                    modrinth_deps: vec![],
                    declared_deps: vec![],
                    loader_reqs: None,
                    needs_runtime: vec![],
                    provides_runtime: vec![],
                    embedded: None,
                    embedded_read: false,
                    builds: None,
                },
                JarSeed {
                    sha1: "sha_noid".into(),
                    size_bytes: 50,
                    channel: None,
                    modid: None,
                    extra_modids: vec![],
                    version: None,
                    project_id: None,
                    loaders: vec![],
                    mc_versions: vec![],
                    requires: vec![],
                    filename: Some("mystery.jar".into()),
                    name: None,
                    author: None,
                    slug: None,
                    modrinth_version_id: None,
                    owned_packages: vec![],
                    class_names: vec![],
                    mixin_needs: vec![],
                    hard_refs: vec![],
                    optional_refs: vec![],
                    side: None,
                    side_confidence: None,
                    match_policy: None,
                    kind: None,
                    modrinth_deps: vec![],
                    declared_deps: vec![],
                    loader_reqs: None,
                    needs_runtime: vec![],
                    provides_runtime: vec![],
                    embedded: None,
                    embedded_read: false,
                    builds: None,
                },
            ],
            packs: vec![PackSeed {
                pack_id: "Industrial".into(),
                pack_version: "2026.06.06".into(),
                mc_version: "1.12.2".into(),
                loader_id: Some("forge".into()),
                loader_version: Some("14.23".into()),
                java_major: Some(8),
                fingerprint: Some("fp_test".into()),
                mods: vec![
                    BuildModSeed {
                        sha1: "sha_a".into(),
                        filename: "appleskin.jar".into(),
                        required: true,
                        default_enabled: true,
                    },
                    BuildModSeed {
                        sha1: "sha_b".into(),
                        filename: "jei.jar".into(),
                        required: true,
                        default_enabled: true,
                    },
                ],
                conflicts: vec![("sha_a".into(), "sha_b".into())],
            }],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        }
    }

    #[test]
    fn write_scan_harvests_idempotently_and_preserves_authored() {
        let r = Registry::open_in_memory().unwrap();
        let scan = sample();

        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(
            rep.jars_no_identity, 1,
            "the no-modid no-modrinth jar is skipped"
        );
        assert_eq!(rep.mod_versions, 2);

        r.with_conn(|c| {
            // modid + project_id collapse to one identity
            let by_modid = queries::mod_id_for_alias(c, "modid", "appleskin")?;
            let by_proj = queries::mod_id_for_alias(c, "modrinth", "EsAfb37o")?;
            assert!(by_modid.is_some() && by_modid == by_proj);
            // write_scan stores requires verbatim; pseudo-dep filtering happens
            // in scan() (covered by filter_deps_drops_platform_pseudo_deps), so
            // the sample's ["appleskin","forge"] both land here.
            let req: i64 = c.query_row(
                "SELECT count(*) FROM relation WHERE kind='requires'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(req, 2);
            // conflict recorded both directions
            let conf: i64 = c.query_row(
                "SELECT count(*) FROM relation WHERE kind='conflicts'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(conf, 2);
            // the build's content fingerprint lands in pack_build
            let fp: Option<String> = c.query_row(
                "SELECT fingerprint FROM pack_build WHERE pack_id='Industrial'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(fp.as_deref(), Some("fp_test"));
            // human metadata from the seed lands on the mods row
            let apple = queries::mod_id_for_alias(c, "modid", "appleskin")?.unwrap();
            let (name, author, slug): (Option<String>, Option<String>, Option<String>) = c
                .query_row(
                    "SELECT canonical_name, author, slug FROM mods WHERE id = ?1",
                    [apple],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            assert_eq!(name.as_deref(), Some("AppleSkin"));
            assert_eq!(author.as_deref(), Some("squeek502"));
            assert_eq!(slug.as_deref(), Some("appleskin"));
            let mrv: Option<String> = c.query_row(
                "SELECT modrinth_version_id FROM mod_version WHERE sha1 = 'sha_a'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(mrv.as_deref(), Some("mrv_apple"));
            Ok(())
        })
        .unwrap();

        // idempotent re-run
        let rep2 = r.with_txn(|c| write_scan(c, &scan, "T1")).unwrap();
        assert_eq!(rep2.mods, rep.mods);
        assert_eq!(rep2.mod_versions, rep.mod_versions);
        assert_eq!(rep2.relations, rep.relations);
        assert_eq!(rep2.builds, rep.builds);

        // promote a row to authored, re-harvest, confirm it survives untouched
        r.with_txn(|c| {
            c.execute(
                "UPDATE mod_version SET source='authored', version='AUTH' WHERE sha1='sha_b'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        r.with_txn(|c| write_scan(c, &scan, "T2")).unwrap();
        r.with_conn(|c| {
            let v: String = c.query_row(
                "SELECT version FROM mod_version WHERE sha1='sha_b'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(v, "AUTH");
            Ok(())
        })
        .unwrap();
    }

    // scan() learned a Modrinth re-upload's forge modid by fetching its jar (IC2,
    // shipped from Modrinth, bytes not in the local cache): the seed then carries
    // both the modid and the project id. write_scan must fold them into one mod so
    // an addon's modid-keyed dependency (`ic2`) resolves to the Modrinth mod, and
    // the project is thereafter known so the fetch never repeats.
    #[test]
    fn write_scan_merges_learned_modid_onto_modrinth_mod() {
        let r = Registry::open_in_memory().unwrap();
        let mut ic2 = jar("sha_ic2", "ic2", Some("2.8"), vec!["forge".into()]);
        ic2.project_id = Some("wTncj5gs".into());
        let mut addon = jar("sha_addon", "advmachines", Some("1"), vec!["forge".into()]);
        addon.requires = vec!["ic2".into()];
        let scan = ScanData {
            jars: vec![ic2, addon],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 1,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let by_modid =
                queries::mod_id_for_selector(c, "ic2")?.expect("ic2 selector resolves to a mod");
            let by_project = queries::mod_id_for_alias(c, "modrinth", "wTncj5gs")?
                .expect("the modrinth project alias exists");
            assert_eq!(
                by_modid, by_project,
                "the forge modid and the modrinth project id name the same mod"
            );
            let known = queries::modrinth_projects_with_modid(c)?;
            assert!(
                known.contains("wTncj5gs"),
                "the project now carries a modid alias, so the fetch is skipped next harvest"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn write_scan_links_selfhosted_provider_to_a_modrinth_dep_project() {
        // Quark depends on AutoRegLib by its Modrinth project (NvZ9ZhwE); the mirror
        // re-hosts AutoRegLib as a self-hosted jar under modid `autoreglib`, unlinked
        // to that project. The scan resolved the project slug; write_scan attaches the
        // project alias to the self-hosted mod so the modrinth:<project> dep resolves.
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![jar(
                "sha_arl",
                "autoreglib",
                Some("1"),
                vec!["forge".into()],
            )],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: HashMap::from([("NvZ9ZhwE".to_string(), "autoreglib".to_string())]),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.modrinth_selfhost_links, 1);
        r.with_conn(|c| {
            let by_modid = queries::mod_id_for_selector(c, "autoreglib")?.unwrap();
            assert_eq!(
                queries::mod_id_for_selector(c, "modrinth:NvZ9ZhwE")?,
                Some(by_modid),
                "the project-keyed dep now resolves to the self-hosted provider"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn write_scan_reconciles_a_slug_matched_identity_split() {
        // AutoRegLib is two rows no single artifact bridges: a cache jar under modid
        // `autoreglib`, and a Modrinth twin (a different jar) carrying project
        // NvZ9ZhwE plus slug `autoreglib`. The slug==modid match must fold them so a
        // modrinth:<project> dependency and a modid placement resolve to one mod.
        let r = Registry::open_in_memory().unwrap();
        let cache = jar("sha_cache", "autoreglib", Some("1.6"), vec!["forge".into()]);
        let mut twin = jar("sha_twin", "unused", Some("1.6"), vec!["forge".into()]);
        twin.modid = None;
        twin.project_id = Some("NvZ9ZhwE".into());
        twin.slug = Some("autoreglib".into());
        let scan = ScanData {
            jars: vec![cache, twin],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let by_modid = queries::mod_id_for_selector(c, "autoreglib")?.unwrap();
            assert_eq!(
                queries::mod_id_for_selector(c, "modrinth:NvZ9ZhwE")?,
                Some(by_modid),
                "the slug-matched split folded to one mod"
            );
            let mods: i64 = c.query_row("SELECT count(*) FROM mods", [], |r| r.get(0))?;
            assert_eq!(mods, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn selfhost_link_yields_to_an_existing_modrinth_owner() {
        // Modrinth identity has priority: when a real Modrinth mod already owns the
        // project, the self-hosted modid mod is not relinked to it.
        let r = Registry::open_in_memory().unwrap();
        let existing = r
            .with_txn(|c| {
                let m = upsert::upsert_mod_by_alias(c, &[("modrinth", "NvZ9ZhwE")], "T0")?;
                upsert::upsert_mod_version(c, m, "1", &["forge"], "sha_real", 1, None, None, "T0")?;
                Ok(m)
            })
            .unwrap();
        let scan = ScanData {
            jars: vec![jar(
                "sha_arl",
                "autoreglib",
                Some("1"),
                vec!["forge".into()],
            )],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: HashMap::from([("NvZ9ZhwE".to_string(), "autoreglib".to_string())]),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T1")).unwrap();
        assert_eq!(
            rep.modrinth_selfhost_links, 0,
            "no self-host link is made while a Modrinth owner exists"
        );
        r.with_conn(|c| {
            assert_eq!(
                queries::mod_id_for_selector(c, "modrinth:NvZ9ZhwE")?,
                Some(existing),
                "the project still resolves to the Modrinth mod"
            );
            let arl = queries::mod_id_for_selector(c, "autoreglib")?.unwrap();
            assert_ne!(arl, existing, "the self-hosted mod stays a distinct row");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_degraded_modrinth_leg_keeps_the_last_good_relations() {
        let r = Registry::open_in_memory().unwrap();
        // healthy run first: sample's appleskin/jei land, including a modrinth
        // relation seeded by hand on top of it
        let scan = sample();
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn_mut(|c| {
            let apple = queries::mod_id_for_alias(c, "modid", "appleskin")?.unwrap();
            upsert::upsert_relation(
                c,
                apple,
                None,
                "somedep",
                None,
                crate::registry::model::RelKind::Requires,
                None,
                crate::registry::model::Source::Modrinth,
                "T0",
            )?;
            Ok(())
        })
        .unwrap();
        let count = |r: &Registry, src: &str| -> i64 {
            r.with_conn(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM relation WHERE source = ?1",
                    [src],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(count(&r, "modrinth"), 1);

        // degraded run: the modrinth layer survives untouched
        let mut degraded = sample();
        degraded.modrinth_leg_ok = false;
        r.with_txn(|c| write_scan(c, &degraded, "T1")).unwrap();
        assert_eq!(
            count(&r, "modrinth"),
            1,
            "upstream weather must not erase the modrinth relation layer"
        );

        // healthy run again: the layer is authoritative and rewritten (the
        // hand-seeded edge is not in the scan, so it goes away)
        r.with_txn(|c| write_scan(c, &sample(), "T2")).unwrap();
        assert_eq!(count(&r, "modrinth"), 0);
    }

    #[test]
    fn write_scan_registers_every_modid_a_bundled_jar_declares() {
        // ForgeMultipart ships three mods in one jar (forgemultipartcbe +
        // minecraftmultipartcbe + microblockcbe); a dependency on any bundled modid
        // must resolve to the jar that provides it, so each becomes an alias.
        let r = Registry::open_in_memory().unwrap();
        let mut fmp = jar(
            "sha_fmp",
            "forgemultipartcbe",
            Some("2.6"),
            vec!["forge".into()],
        );
        fmp.extra_modids = vec![
            "forgemultipartcbe".into(),
            "minecraftmultipartcbe".into(),
            "microblockcbe".into(),
        ];
        let scan = ScanData {
            jars: vec![fmp],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let primary = queries::mod_id_for_selector(c, "forgemultipartcbe")?.unwrap();
            assert_eq!(
                queries::mod_id_for_selector(c, "minecraftmultipartcbe")?,
                Some(primary),
                "a bundled modid resolves to the jar's mod"
            );
            assert_eq!(
                queries::mod_id_for_selector(c, "microblockcbe")?,
                Some(primary)
            );
            let mods: i64 = c.query_row("SELECT count(*) FROM mods", [], |r| r.get(0))?;
            assert_eq!(mods, 1, "all three bundled modids land on one mod");
            Ok(())
        })
        .unwrap();
    }

    fn jar(sha: &str, modid: &str, version: Option<&str>, loaders: Vec<String>) -> JarSeed {
        JarSeed {
            sha1: sha.into(),
            size_bytes: 1,
            channel: None,
            modid: Some(modid.into()),
            extra_modids: vec![],
            version: version.map(Into::into),
            project_id: None,
            loaders,
            mc_versions: vec![],
            requires: vec![],
            filename: Some(format!("{sha}.jar")),
            name: None,
            author: None,
            slug: None,
            modrinth_version_id: None,
            owned_packages: vec![],
            class_names: vec![],
            mixin_needs: vec![],
            hard_refs: vec![],
            optional_refs: vec![],
            side: None,
            side_confidence: None,
            match_policy: None,
            kind: None,
            modrinth_deps: vec![],
            declared_deps: vec![],
            loader_reqs: None,
            needs_runtime: vec![],
            provides_runtime: vec![],
            embedded: None,
            embedded_read: false,
            builds: None,
        }
    }

    /// A jar seed carrying bytecode-derived facts, for the derivation tests.
    fn dseed(
        sha: &str,
        modid: &str,
        owned: &[&str],
        hard: &[&str],
        opt: &[&str],
        side: Option<&str>,
    ) -> JarSeed {
        let strs = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        JarSeed {
            sha1: sha.into(),
            size_bytes: 1,
            channel: None,
            modid: Some(modid.into()),
            extra_modids: vec![],
            version: Some("1".into()),
            project_id: None,
            loaders: vec!["forge".into()],
            mc_versions: vec![],
            requires: vec![],
            filename: Some(format!("{sha}.jar")),
            name: None,
            author: None,
            slug: None,
            modrinth_version_id: None,
            owned_packages: strs(owned),
            class_names: vec![],
            mixin_needs: vec![],
            hard_refs: strs(hard),
            optional_refs: strs(opt),
            side: side.map(String::from),
            side_confidence: side.map(|_| "high".to_string()),
            match_policy: None,
            kind: Some("mod".into()),
            modrinth_deps: vec![],
            declared_deps: vec![],
            loader_reqs: None,
            needs_runtime: vec![],
            provides_runtime: vec![],
            embedded: None,
            embedded_read: false,
            builds: None,
        }
    }

    /// A Modrinth-identified jar seed carrying `version.dependencies`
    /// (project_id, dependency_type, optional pinned version_id).
    fn mseed(
        sha: &str,
        modid: &str,
        project_id: &str,
        deps: &[(&str, &str, Option<&str>)],
    ) -> JarSeed {
        let mut s = dseed(sha, modid, &[], &[], &[], None);
        s.project_id = Some(project_id.into());
        s.modrinth_deps = deps
            .iter()
            .map(|(p, t, v)| ModrinthDepSeed {
                project_id: Some(p.to_string()),
                dep_type: t.to_string(),
                version_id: v.map(String::from),
                file_name: None,
            })
            .collect();
        s
    }

    // The bridge fact the resolver needs but nobody ever wrote: harvesting the
    // connector emits `provides loader:fabric` off the shipped bridge table, so a
    // fabric jar in a neoforge pack reads as carried instead of dead (#50).
    #[test]
    fn write_scan_emits_the_loader_capability_of_a_known_bridge() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            // u58R1TMW is the seeded Sinytra Connector project
            jars: vec![mseed("sha_conn", "connector", "u58R1TMW", &[])],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(
            rep.loader_bridges, 1,
            "the connector declares what it carries"
        );

        let edges = r
            .with_conn(|c| {
                let id = queries::mod_id_for_alias(c, "modrinth", "u58R1TMW")?.unwrap();
                queries::relations_from(c, id)
            })
            .unwrap();
        let provides: Vec<&str> = edges
            .iter()
            .filter(|e| e.kind == RelKind::Provides)
            .map(|e| e.target.as_str())
            .collect();
        assert_eq!(provides, vec!["loader:fabric"]);

        // a mod the table does not name gets no capability invented for it
        let plain = ScanData {
            jars: vec![mseed("sha_plain", "plain", "SOMEPROJ", &[])],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &plain, "T1")).unwrap();
        assert_eq!(rep.loader_bridges, 0);
    }

    // The scala/kotlin classpath need STOP_PREFIXES hides from the edge graph:
    // a jar that references the runtime emits `requires runtime:<lang>`, its
    // carrier emits `provides runtime:<lang>`, and the resolver's existing
    // capability pass reconciles them -- reporting the gap when no carrier is in
    // the pack (the Scala-on-Cleanroom crash, caught before boot).
    #[test]
    fn write_scan_emits_runtime_capability_edges() {
        let r = Registry::open_in_memory().unwrap();
        let mut needer = dseed("sha_bdlib", "bdlib", &["net/bdew/lib"], &[], &[], None);
        needer.needs_runtime = vec!["scala".into()];
        let mut carrier = dseed(
            "sha_scalar",
            "scalar",
            &["com/cleanroommc/scalar"],
            &[],
            &[],
            None,
        );
        carrier.provides_runtime = vec!["scala".into()];
        let scan = ScanData {
            jars: vec![needer, carrier],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();

        let edges = |modid: &str| {
            r.with_conn(|c| {
                let id = queries::mod_id_for_alias(c, "modid", modid)?.unwrap();
                queries::relations_from(c, id)
            })
            .unwrap()
        };
        assert!(
            edges("bdlib")
                .iter()
                .any(|e| e.kind == RelKind::Requires && e.target == "runtime:scala"),
            "the scala mod requires the runtime capability"
        );
        assert!(
            edges("scalar")
                .iter()
                .any(|e| e.kind == RelKind::Provides && e.target == "runtime:scala"),
            "the carrier provides it"
        );
    }

    /// A non-Modrinth jar seed carrying modern declared deps (modid, kind, range).
    fn ddseed(sha: &str, modid: &str, deps: &[(&str, RelKind, Option<&str>)]) -> JarSeed {
        let mut s = dseed(sha, modid, &[], &[], &[], None);
        s.declared_deps = deps
            .iter()
            .map(|(m, k, v)| (m.to_string(), *k, None, v.map(String::from)))
            .collect();
        s
    }

    // The core of #40: owned packages populate the index, references resolve to
    // inferred requires/optional_dep edges, a jar's own reference makes no
    // self-edge, and the derived side lands on the artifact.
    #[test]
    fn write_scan_derives_inferred_edges_and_side() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![
                dseed(
                    "sha_ae2",
                    "appliedenergistics2",
                    &["appeng/api", "appeng/core"],
                    &["appeng/api"], // own package -> must NOT self-edge
                    &[],
                    Some("both"),
                ),
                dseed(
                    "sha_stuff",
                    "ae2stuff",
                    &["ae2stuff/block"],
                    &["appeng/api"],
                    &[],
                    None,
                ),
                dseed("sha_jei", "jei", &["mezz/jei"], &[], &[], None),
                dseed(
                    "sha_jeibees",
                    "jeibees",
                    &["jeibees/core"],
                    &[],
                    &["mezz/jei"],
                    None,
                ),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };

        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(
            rep.inferred_requires, 1,
            "ae2stuff -> AE2 (AE2's self-ref skipped)"
        );
        assert_eq!(rep.inferred_optional, 1, "jeibees -> JEI (optional)");
        assert_eq!(rep.sides_derived, 1);

        r.with_conn(|c| {
            let stuff = queries::mod_id_for_alias(c, "modid", "ae2stuff")?.unwrap();
            let (target, kind, source): (String, String, String) = c.query_row(
                "SELECT target_modid, kind, source FROM relation WHERE from_mod_id = ?1",
                [stuff],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(
                (target.as_str(), kind.as_str(), source.as_str()),
                ("appliedenergistics2", "requires", "inferred")
            );

            let jeibees = queries::mod_id_for_alias(c, "modid", "jeibees")?.unwrap();
            let (t2, k2): (String, String) = c.query_row(
                "SELECT target_modid, kind FROM relation WHERE from_mod_id = ?1",
                [jeibees],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((t2.as_str(), k2.as_str()), ("jei", "optional_dep"));

            let ae2 = queries::mod_id_for_alias(c, "modid", "appliedenergistics2")?.unwrap();
            let self_edges: i64 = c.query_row(
                "SELECT count(*) FROM relation WHERE from_mod_id = ?1",
                [ae2],
                |r| r.get(0),
            )?;
            assert_eq!(
                self_edges, 0,
                "no self-dependency from an own-package reference"
            );

            let (kind, side): (String, Option<String>) = c.query_row(
                "SELECT kind, side FROM jar_class WHERE sha1 = 'sha_ae2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((kind.as_str(), side.as_deref()), ("mod", Some("both")));
            assert_eq!(queries::owner_mod_for_prefix(c, "appeng/api")?, Some(ae2));
            Ok(())
        })
        .unwrap();

        // idempotent: inferred edges are wiped and rebuilt, never duplicated
        let rep2 = r.with_txn(|c| write_scan(c, &scan, "T1")).unwrap();
        assert_eq!(rep2.inferred_requires, 1);
        assert_eq!(rep2.inferred_optional, 1);
        r.with_conn(|c| {
            let total: i64 = c.query_row(
                "SELECT count(*) FROM relation WHERE source = 'inferred'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(total, 2, "no duplicate inferred edges after re-harvest");
            Ok(())
        })
        .unwrap();
    }

    // FTB Library's bytecode references JEI from its @JeiPlugin -- an optional
    // integration, not a hard dependency. A purely-inferred (bytecode) hard
    // reference to an item viewer must land optional, so swapping JEI for REI does
    // not report jei as a missing dependency.
    #[test]
    fn write_scan_downgrades_an_inferred_integration_host_to_optional() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![
                dseed("sha_jei", "jei", &["mezz/jei"], &[], &[], None),
                dseed(
                    "sha_ftb",
                    "ftblibrary",
                    &["dev/ftb/mods/ftblibrary"],
                    &["mezz/jei"], // hard bytecode ref to an item viewer
                    &[],
                    None,
                ),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(
            rep.inferred_requires, 0,
            "an inferred item-viewer reference is not a hard requirement"
        );
        assert_eq!(
            rep.inferred_optional, 1,
            "it lands as an optional integration"
        );
        r.with_conn(|c| {
            let ftb = queries::mod_id_for_alias(c, "modid", "ftblibrary")?.unwrap();
            let (target, kind): (String, String) = c.query_row(
                "SELECT target_modid, kind FROM relation WHERE from_mod_id = ?1",
                [ftb],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((target.as_str(), kind.as_str()), ("jei", "optional_dep"));
            Ok(())
        })
        .unwrap();
    }

    // A prefix owned by two mods is an ambiguous shaded library: it resolves to no
    // single owner, so it yields no edge.
    #[test]
    fn write_scan_skips_ambiguous_shaded_prefix() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![
                dseed(
                    "sha_a",
                    "moda",
                    &["org/shaded", "moda/core"],
                    &[],
                    &[],
                    None,
                ),
                dseed(
                    "sha_b",
                    "modb",
                    &["org/shaded", "modb/core"],
                    &[],
                    &[],
                    None,
                ),
                dseed("sha_c", "modc", &["modc/core"], &["org/shaded"], &[], None),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.inferred_requires, 0, "ambiguous prefix -> no edge");
    }

    // Modrinth's version.dependencies are authoritative: they become typed edges
    // in the `modrinth:<project_id>` namespace, embedded/self deps are dropped,
    // and the bytecode inference is suppressed for the Modrinth mod.
    #[test]
    fn write_scan_takes_modrinth_deps_and_suppresses_bytecode() {
        let r = Registry::open_in_memory().unwrap();
        let mut moda = mseed(
            "sha_a",
            "moda",
            "PROJ_A",
            &[
                ("PROJ_LIB", "required", Some("VER123")), // pinned to an exact version
                ("PROJ_OPT", "optional", None),
                ("PROJ_BAD", "incompatible", None),
                ("PROJ_EMB", "embedded", None), // bundled -> no edge
                ("PROJ_A", "required", None),   // self -> skipped
            ],
        );
        // a real bytecode reference AND a jar declaration that would each be an edge
        // if not suppressed -- Modrinth's version.dependencies is the sole source
        moda.hard_refs = vec!["appeng/api".into()];
        moda.declared_deps = vec![("suppressed".into(), RelKind::Requires, None, None)];
        let scan = ScanData {
            jars: vec![
                moda,
                dseed("sha_ae2", "ae2", &["appeng/api"], &[], &[], None),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };

        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.modrinth_deps, 3, "required + optional + incompatible");
        assert_eq!(
            rep.inferred_requires, 0,
            "bytecode suppressed for a Modrinth mod"
        );
        assert_eq!(
            rep.declared_deps, 0,
            "jar declaration suppressed for a Modrinth mod"
        );

        r.with_conn(|c| {
            let moda_id = queries::mod_id_for_alias(c, "modid", "moda")?.unwrap();
            let mut stmt = c.prepare(
                "SELECT target_modid, kind, source, target_version_range FROM relation
                 WHERE from_mod_id = ?1 ORDER BY target_modid",
            )?;
            let rows = stmt
                .query_map([moda_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                rows,
                vec![
                    (
                        "modrinth:PROJ_BAD".into(),
                        "conflicts".into(),
                        "modrinth".into(),
                        None,
                    ),
                    // required dep pinned to its exact Modrinth version_id
                    (
                        "modrinth:PROJ_LIB".into(),
                        "requires".into(),
                        "modrinth".into(),
                        Some("VER123".into()),
                    ),
                    (
                        "modrinth:PROJ_OPT".into(),
                        "optional_dep".into(),
                        "modrinth".into(),
                        None,
                    ),
                ],
                "typed Modrinth edges with a version pin; embedded + self dropped; no inferred edge"
            );
            Ok(())
        })
        .unwrap();
    }

    // The hybrid case: a Modrinth mod's external dependency (no target project,
    // a bare file name) resolves against the mirror's own knowledge -- an
    // artifact by that exact filename, else the filename stem as a modid --
    // and an unresolvable one lands in the external: namespace so the resolver
    // can report it as out-of-ecosystem.
    #[test]
    fn write_scan_resolves_external_deps_through_the_mirror() {
        let r = Registry::open_in_memory().unwrap();
        let mut host = mseed("sha_host", "hostmod", "PROJ_H", &[]);
        host.modrinth_deps = vec![
            ModrinthDepSeed {
                project_id: None,
                dep_type: "required".into(),
                version_id: None,
                file_name: Some("CustomNPCs.jar".into()),
            },
            ModrinthDepSeed {
                project_id: None,
                dep_type: "required".into(),
                version_id: None,
                file_name: Some("Unknown-1.0.jar".into()),
            },
        ];
        let mut npc = jar("sha_npc", "customnpcs", Some("1"), vec!["forge".into()]);
        npc.filename = Some("CustomNPCs.jar".into());
        let scan = ScanData {
            jars: vec![host, npc],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let host_id = queries::mod_id_for_alias(c, "modid", "hostmod")?.unwrap();
            let mut stmt = c.prepare(
                "SELECT target_modid FROM relation WHERE from_mod_id = ?1 ORDER BY target_modid",
            )?;
            let targets = stmt
                .query_map([host_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                targets,
                vec![
                    "customnpcs".to_string(),
                    "external:Unknown-1.0.jar".to_string()
                ],
                "known filename bridges to the mod's selector; unknown stays external"
            );
            Ok(())
        })
        .unwrap();
    }

    // A self-hosted modern jar (no Modrinth): its declared metadata becomes typed,
    // version-ranged jar-meta edges.
    #[test]
    fn write_scan_takes_modern_declared_deps() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![ddseed(
                "sha_m",
                "mymod",
                &[
                    ("jei", RelKind::Requires, Some("[15,)")),
                    ("architectury", RelKind::OptionalDep, None),
                    ("badmod", RelKind::Conflicts, None),
                ],
            )],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.declared_deps, 3);

        r.with_conn(|c| {
            let mymod = queries::mod_id_for_alias(c, "modid", "mymod")?.unwrap();
            let mut stmt = c.prepare(
                "SELECT target_modid, kind, source, target_version_range FROM relation
                 WHERE from_mod_id = ?1 ORDER BY target_modid",
            )?;
            let rows = stmt
                .query_map([mymod], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                rows,
                vec![
                    (
                        "architectury".into(),
                        "optional_dep".into(),
                        "jar-meta".into(),
                        None,
                    ),
                    ("badmod".into(), "conflicts".into(), "jar-meta".into(), None),
                    (
                        "jei".into(),
                        "requires".into(),
                        "jar-meta".into(),
                        Some("[15,)".into()),
                    ),
                ],
                "typed declared edges with version ranges, sourced jar-meta"
            );
            Ok(())
        })
        .unwrap();
    }

    // A jar with modern-manifest declared deps is on the manifest tier of the
    // cascade: the loader enforces hard deps there, so the bytecode inference
    // is suppressed for it -- and when a dual-metadata jar's mcmod.info and
    // manifest disagree on a target's kind, the manifest edge outranks.
    #[test]
    fn manifest_deps_suppress_bytecode_and_outrank_mcmod() {
        let r = Registry::open_in_memory().unwrap();
        let mut a = ddseed(
            "sha_m",
            "modernmod",
            &[("truelib", RelKind::Requires, None)],
        );
        a.hard_refs = vec!["appeng/api".into()]; // would be an edge if not suppressed
        a.requires = vec!["truelib".into()]; // mcmod spelling of the same dep
        let scan = ScanData {
            jars: vec![a, dseed("sha_ae2", "ae2", &["appeng/api"], &[], &[], None)],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(
            rep.inferred_requires, 0,
            "bytecode suppressed for a manifest-tier jar"
        );
        r.with_conn(|c| {
            let m = queries::mod_id_for_alias(c, "modid", "modernmod")?.unwrap();
            let confidences: Vec<i64> = {
                let mut stmt = c.prepare(
                    "SELECT confidence FROM relation WHERE from_mod_id = ?1 AND target_modid = 'truelib'
                     ORDER BY confidence DESC",
                )?;
                stmt.query_map([m], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            assert_eq!(
                confidences,
                vec![55],
                "the manifest edge occupies the deduped slot at its higher rank"
            );
            Ok(())
        })
        .unwrap();
    }

    // A Modrinth mod whose upstream version.dependencies is empty is NOT
    // authoritative: its jar declaration and bytecode still apply, so it does not
    // end up edgeless just because its Modrinth page is bare.
    #[test]
    fn empty_modrinth_deps_does_not_suppress_the_fallback() {
        let r = Registry::open_in_memory().unwrap();
        let mut moda = mseed("sha_a", "moda", "PROJ_A", &[]); // Modrinth, but no deps
        moda.hard_refs = vec!["appeng/api".into()];
        let scan = ScanData {
            jars: vec![
                moda,
                dseed("sha_ae2", "ae2", &["appeng/api"], &[], &[], None),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.modrinth_deps, 0);
        assert_eq!(
            rep.inferred_requires, 1,
            "bytecode fills in when Modrinth declared nothing"
        );
        r.with_conn(|c| {
            let moda_id = queries::mod_id_for_alias(c, "modid", "moda")?.unwrap();
            let target: String = c.query_row(
                "SELECT target_modid FROM relation WHERE from_mod_id = ?1 AND source = 'inferred'",
                [moda_id],
                |r| r.get(0),
            )?;
            assert_eq!(target, "ae2");
            Ok(())
        })
        .unwrap();
    }

    // The single-pass jar reader pulls every fact from one zip open: loader
    // marker, bytecode graph, mcmod.info, and modern metadata -- with
    // neoforge.mods.toml winning over a co-present mods.toml.
    #[test]
    fn read_jar_single_pass_extracts_all_facts() {
        use super::super::classfile::fixtures::{build_class, jar};
        let cls = build_class("mymod/Main", &["appeng/api/AEApi"], false, None);
        let bytes = jar(&[
            ("mymod/Main.class", &cls),
            ("mcmod.info", br#"[{"modid":"mymod","name":"MyMod"}]"#),
            (
                "META-INF/mods.toml",
                b"[[mods]]\nmodId=\"legacy\"\n[[dependencies.legacy]]\nmodId=\"legacydep\"\nmandatory=true",
            ),
            (
                "META-INF/neoforge.mods.toml",
                b"[[mods]]\nmodId=\"mymod\"\n[[dependencies.mymod]]\nmodId=\"jei\"\ntype=\"required\"",
            ),
        ]);
        let r = read_jar(&bytes);
        // the NeoForge marker file separates a NeoForge build from a Forge one
        assert_eq!(r.facts.loader.as_deref(), Some("neoforge"));
        assert!(r.bytecode.owned.contains("mymod"));
        assert!(r.bytecode.hard_refs.contains("appeng/api"));
        assert_eq!(r.mcmod.map(|i| i.modid), Some("mymod".to_string()));
        assert_eq!(
            r.modmeta.modid.as_deref(),
            Some("mymod"),
            "neoforge.mods.toml wins over mods.toml"
        );
        assert_eq!(
            r.modmeta
                .deps
                .iter()
                .map(|d| d.modid.as_str())
                .collect::<Vec<_>>(),
            vec!["jei"]
        );
    }

    // Scalar: a coremod whose whole job is to hand Scala to the classpath, which
    // it carries as `ContainedDeps` rather than as loose classes. The reader has
    // to read the provider signal off the manifest, because the consumers of
    // `runtime:scala` are only answerable by a jar that provides it -- and this
    // reader is the one the harvest uses, so a signal it drops is a relation the
    // registry never gets.
    #[test]
    fn read_jar_reads_a_contained_deps_runtime_provider() {
        use super::super::classfile::fixtures::{build_class, jar};
        let cls = build_class(
            "com/cleanroommc/scalar/ScalarLoadingPlugin",
            &["scala/Predef"],
            false,
            None,
        );
        let bytes = jar(&[
            ("com/cleanroommc/scalar/ScalarLoadingPlugin.class", &cls),
            ("mcmod.info", br#"[{"modid":"scalar","name":"Scalar"}]"#),
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nContainedDeps: scala-library-2.11.1.jar scala-reflect-2.11.1.jar\r\nFMLCorePlugin: com.cleanroommc.scalar.ScalarLoadingPlugin\r\n",
            ),
        ]);
        let r = read_jar(&bytes);
        assert!(
            r.bytecode.provides_runtime.contains("scala"),
            "a ContainedDeps scala-library reads as the provider"
        );
        assert!(
            r.bytecode.needs_runtime.is_empty(),
            "the provider's own scala reference is not a need"
        );
    }

    // The other half of the provider signal: a jar shipping the runtime classes
    // loose rather than as contained jars.
    #[test]
    fn read_jar_reads_loose_runtime_classes_as_a_provider() {
        use super::super::classfile::fixtures::{build_class, jar};
        let seq = build_class("scala/collection/Seq", &[], false, None);
        let bytes = jar(&[
            ("scala/collection/Seq.class", &seq),
            ("mcmod.info", br#"[{"modid":"carrier","name":"Carrier"}]"#),
        ]);
        let r = read_jar(&bytes);
        assert!(r.bytecode.provides_runtime.contains("scala"));
    }

    // Chisel/HatStand class: a Forge mod shipping no mcmod.info or mods.toml, its
    // identity only in the class-level @Mod(modid=...). The reader must still name
    // it and mark it forge (the annotation is Forge-specific), so it is not skipped
    // as identity-less and stays visible on the mirror.
    #[test]
    fn read_jar_uses_mod_annotation_modid_and_marks_forge() {
        use super::super::classfile::fixtures::{build_class_modid, jar};
        let cls = build_class_modid("team/chisel/Chisel", "chisel");
        let bytes = jar(&[("team/chisel/Chisel.class", &cls)]);
        let r = read_jar(&bytes);
        assert_eq!(
            r.bytecode.mod_id.as_deref(),
            Some("chisel"),
            "modid comes from the @Mod annotation when no metadata file is present"
        );
        assert_eq!(
            r.facts.loader.as_deref(),
            Some("forge"),
            "an @Mod annotation implies forge even without a marker file"
        );
        assert!(r.mcmod.is_none(), "no mcmod.info in the jar");
    }

    // Ars Nouveau 4.2.4: a Forge jar listing GeckoLib in its jar-in-jar
    // metadata. The nested jar leaves its version to a gradle placeholder its
    // own manifest answers, and a jar beside it that the listing does not name
    // is not one the loader loads.
    #[test]
    fn read_jar_reads_the_mods_its_jar_in_jar_lists() {
        use super::super::classfile::fixtures::jar;
        let gecko = jar(&[
            (
                "META-INF/mods.toml",
                b"modLoader=\"javafml\"\n[[mods]]\nmodId=\"geckolib\"\nversion=\"${file.jarVersion}\"",
            ),
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nImplementation-Version: 4.2.1\r\n",
            ),
        ]);
        let stray = jar(&[("META-INF/mods.toml", b"[[mods]]\nmodId=\"stray\"")]);
        let listing = br#"{"jars":[{"identifier":{"group":"software.bernie.geckolib","artifact":"geckolib-forge-1.20.1"},
            "version":{"range":"[4.0,)","artifactVersion":"4.2.0"},"path":"META-INF/jarjar/geckolib.jar"}]}"#;
        let bytes = jar(&[
            (
                "META-INF/mods.toml",
                b"[[mods]]\nmodId=\"ars_nouveau\"\nversion=\"4.2.4\"",
            ),
            ("META-INF/jarjar/metadata.json", listing),
            ("META-INF/jarjar/geckolib.jar", &gecko),
            ("META-INF/jarjar/stray.jar", &stray),
        ]);
        let r = read_jar(&bytes);
        assert_eq!(
            r.embedded,
            vec![EmbeddedMod {
                modid: "geckolib".into(),
                version: Some("4.2.1".into()),
                loader: Some("forge".into()),
            }],
            "the listed jar, at the version its own manifest gives"
        );
        assert_eq!(
            r.loaders,
            vec!["forge".to_string()],
            "a Forge jar is Forge whatever it nests"
        );
    }

    // MezzConfig's standalone build: no metadata and no classes of its own, the
    // mod itself nested through jar-in-jar. Published as that mod, so that mod
    // is its identity. A jar with code of its own embedding the same thing is a
    // mod carrying a library, and stays itself.
    #[test]
    fn read_jar_names_a_distribution_wrapper_by_the_mod_it_carries() {
        use super::super::classfile::fixtures::{build_class, jar};
        let inner = jar(&[(
            "META-INF/neoforge.mods.toml",
            b"modLoader=\"javafml\"\n[[mods]]\nmodId=\"mezz_config\"\nversion=\"0.7.1\"",
        )]);
        let listing = br#"{"jars":[{"version":{"artifactVersion":"0.7.1"},
            "path":"META-INF/jarjar/mezz_config-1.21.1-neoforge-0.7.1.jar"}]}"#;
        let wrapper = jar(&[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nFMLModType: GAMELIBRARY\r\n",
            ),
            ("META-INF/jarjar/metadata.json", listing),
            (
                "META-INF/jarjar/mezz_config-1.21.1-neoforge-0.7.1.jar",
                &inner,
            ),
        ]);
        let r = read_jar(&wrapper);
        assert_eq!(r.modmeta.modid.as_deref(), Some("mezz_config"));
        assert_eq!(
            r.modmeta.version.as_deref(),
            Some("0.7.1"),
            "the version is the nested copy's"
        );
        assert_eq!(r.loaders, vec!["neoforge".to_string()]);

        let cls = build_class("mezz/jei/Jei", &[], false, None);
        let carrier = jar(&[
            ("mezz/jei/Jei.class", &cls),
            ("META-INF/jarjar/metadata.json", listing),
            (
                "META-INF/jarjar/mezz_config-1.21.1-neoforge-0.7.1.jar",
                &inner,
            ),
        ]);
        assert!(
            read_jar(&carrier).modmeta.modid.is_none(),
            "a jar with code of its own is not a wrapper"
        );

        // two different mods nested: naming the jar after either would fold
        // the two into one registry identity
        let other = jar(&[(
            "META-INF/neoforge.mods.toml",
            b"[[mods]]\nmodId=\"mixinextras\"\nversion=\"0.4.1\"",
        )]);
        let two = br#"{"jars":[
            {"version":{"artifactVersion":"0.7.1"},"path":"META-INF/jarjar/a.jar"},
            {"version":{"artifactVersion":"0.4.1"},"path":"META-INF/jarjar/b.jar"}]}"#;
        let bundle = jar(&[
            ("META-INF/jarjar/metadata.json", two),
            ("META-INF/jarjar/a.jar", &inner),
            ("META-INF/jarjar/b.jar", &other),
        ]);
        let r = read_jar(&bundle);
        assert_eq!(r.embedded.len(), 2);
        assert!(r.modmeta.modid.is_none(), "{:?}", r.modmeta.modid);
    }

    // A mixin into another mod is a reference the constant pool does not carry
    // as a class (`@Mixin(Target.class)` lives in an annotation), and a build
    // that mixes into a mod does depend on it.
    #[test]
    fn read_jar_counts_a_mixin_target_as_a_reference() {
        use super::super::classfile::fixtures::{ClassSpec, build_class_spec, jar};
        let mixin = build_class_spec(&ClassSpec {
            this: "dev/mine/mixin/HookMixin",
            mixin_value: &["dev/other/core/Hook"],
            ..ClassSpec::default()
        });
        let bytes = jar(&[
            ("dev/mine/mixin/HookMixin.class", &mixin),
            ("META-INF/neoforge.mods.toml", b"[[mods]]\nmodId=\"mine\""),
        ]);
        let r = read_jar(&bytes);
        let build = r.builds.iter().find(|b| b.loader == "neoforge").unwrap();
        assert!(
            build.refs.iter().any(|p| p.starts_with("dev/other")),
            "{:?}",
            build.refs
        );
    }

    // More Enchantment Info 0.4.2: the container has no code, so its builds
    // are the ones it nests, one per loader. The NeoForge build loads through
    // `klf`, names Preloading Tricks optional and never references it.
    #[test]
    fn read_jar_takes_a_containers_builds_from_what_it_nests() {
        use super::super::classfile::fixtures::{build_class, jar};
        let neo_class = build_class(
            "settingdust/mei/neoforge/Entry",
            &["dev/foreign/api/Thing"],
            false,
            None,
        );
        let neo_jar = jar(&[
            ("settingdust/mei/neoforge/Entry.class", &neo_class),
            (
                "META-INF/neoforge.mods.toml",
                b"modLoader = \"klf\"\n[[mods]]\nmodId=\"more_enchantment_info\"\n[[dependencies.more_enchantment_info]]\nmodId=\"preloading_tricks\"\ntype=\"optional\"",
            ),
        ]);
        let fabric = jar(&[(
            "fabric.mod.json",
            br#"{"schemaVersion":1,"id":"more_enchantment_info","depends":{"fabric-api":"*"}}"#,
        )]);
        let root = br#"{"schemaVersion":1,"id":"more_enchantment_info_container",
            "jars":[{"file":"META-INF/jars/fabric.jar"}]}"#;
        let listing = br#"{"jars":[{"path":"META-INF/jars/neo.jar"}]}"#;
        let bytes = jar(&[
            ("fabric.mod.json", root),
            ("META-INF/jarjar/metadata.json", listing),
            ("META-INF/jars/fabric.jar", &fabric),
            ("META-INF/jars/neo.jar", &neo_jar),
        ]);
        let r = read_jar(&bytes);
        let build = |l: &str| r.builds.iter().find(|b| b.loader == l).unwrap();
        let neo = build("neoforge");
        assert_eq!(neo.language.as_deref(), Some("klf"));
        assert_eq!(neo.optional, vec!["preloading_tricks".to_string()]);
        assert!(neo.requires.is_empty());
        assert!(
            neo.refs.iter().any(|p| p.starts_with("dev/foreign")),
            "{:?}",
            neo.refs
        );
        assert!(!neo.owned.is_empty());
        assert_eq!(build("fabric").requires, vec!["fabric-api".to_string()]);
        assert_eq!(
            r.builds.len(),
            2,
            "the code-less root is no build of its own"
        );

        // the same NeoForge build under a Fabric root that has code: the root
        // is the Fabric build, the jar-in-jar listing still carries NeoForge's
        let fabric_class = build_class("settingdust/mei/fabric/Entry", &[], false, None);
        let with_code = jar(&[
            ("settingdust/mei/fabric/Entry.class", &fabric_class),
            (
                "fabric.mod.json",
                br#"{"schemaVersion":1,"id":"more_enchantment_info","depends":{"fabric-api":"*"}}"#,
            ),
            ("META-INF/jarjar/metadata.json", listing),
            ("META-INF/jars/neo.jar", &neo_jar),
        ]);
        let r = read_jar(&with_code);
        let loaders: Vec<&str> = r.builds.iter().map(|b| b.loader.as_str()).collect();
        assert_eq!(loaders, vec!["fabric", "neoforge"]);
        let neo_build = r.builds.iter().find(|b| b.loader == "neoforge").unwrap();
        assert_eq!(neo_build.language.as_deref(), Some("klf"));
    }

    // More Enchantment Info 0.4.2: the root is a Fabric container, and the
    // same mod is nested once per loader. Fabric loads its build through the
    // root's `jars`, Forge and NeoForge theirs through jar-in-jar metadata, so
    // one jar serves all three with no helper.
    #[test]
    fn read_jar_reads_one_jar_for_several_loaders() {
        use super::super::classfile::fixtures::jar;
        let toml = b"[[mods]]\nmodId=\"more_enchantment_info\"\nversion=\"0.4.2\"";
        let neo = jar(&[("META-INF/neoforge.mods.toml", toml)]);
        let forge = jar(&[("META-INF/mods.toml", toml)]);
        let fabric = jar(&[(
            "fabric.mod.json",
            br#"{"schemaVersion":1,"id":"more_enchantment_info","version":"0.4.2"}"#,
        )]);
        let root = br#"{"schemaVersion":1,"id":"more_enchantment_info_container","version":"0.4.2",
            "jars":[{"file":"META-INF/jars/mei-fabric.jar"}]}"#;
        let listing = br#"{"jars":[
            {"version":{"artifactVersion":"0.4.2"},"path":"META-INF/jars/mei-forge.jar"},
            {"version":{"artifactVersion":"0.4.2"},"path":"META-INF/jars/mei-neoforge.jar"}]}"#;
        let bytes = jar(&[
            ("fabric.mod.json", root),
            ("META-INF/jarjar/metadata.json", listing),
            ("META-INF/jars/mei-fabric.jar", &fabric),
            ("META-INF/jars/mei-forge.jar", &forge),
            ("META-INF/jars/mei-neoforge.jar", &neo),
        ]);
        let r = read_jar(&bytes);
        assert_eq!(
            r.facts.loader.as_deref(),
            Some("fabric"),
            "the root alone is a Fabric mod"
        );
        assert_eq!(r.loaders, vec!["fabric", "forge", "neoforge"]);
        let mut nested: Vec<(&str, Option<&str>)> = r
            .embedded
            .iter()
            .map(|e| (e.modid.as_str(), e.loader.as_deref()))
            .collect();
        nested.sort();
        assert_eq!(
            nested,
            vec![
                ("more_enchantment_info", Some("fabric")),
                ("more_enchantment_info", Some("forge")),
                ("more_enchantment_info", Some("neoforge")),
            ]
        );
    }

    fn embedded(modid: &str, version: &str) -> EmbeddedMod {
        EmbeddedMod {
            modid: modid.into(),
            version: Some(version.into()),
            loader: Some("forge".into()),
        }
    }

    // What a jar embeds becomes a `provides` of each nested mod at the version
    // embedded, recorded so a later harvest that does not open the jar again
    // still has it. A nested build of the jar's own mod is the jar itself.
    #[test]
    fn write_scan_provides_what_a_jar_embeds_and_keeps_it_across_harvests() {
        let r = Registry::open_in_memory().unwrap();
        let mut ars = jar(
            "sha_ars",
            "ars_nouveau",
            Some("4.2.4"),
            vec!["forge".into()],
        );
        ars.embedded = Some(vec![
            embedded("geckolib", "4.2.1"),
            embedded("ars_nouveau", "4.2.4"),
        ]);
        ars.embedded_read = true;
        let mut quiet = jar("sha_quiet", "quiet", Some("1"), vec!["forge".into()]);
        quiet.embedded = Some(vec![]);
        quiet.embedded_read = true;
        let scan_of = |jars: Vec<JarSeed>| ScanData {
            jars,
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let provided = |r: &Registry| -> Vec<(String, Option<String>)> {
            r.with_conn(|c| {
                let id = queries::mod_id_for_alias(c, "modid", "ars_nouveau")?.unwrap();
                Ok(queries::relations_from(c, id)?
                    .into_iter()
                    .filter(|e| e.kind == RelKind::Provides)
                    .map(|e| (e.target, e.version_range))
                    .collect())
            })
            .unwrap()
        };

        r.with_txn(|c| write_scan(c, &scan_of(vec![ars.clone(), quiet]), "T0"))
            .unwrap();
        assert_eq!(
            provided(&r),
            vec![("geckolib".to_string(), Some("4.2.1".to_string()))]
        );
        let stored = r.with_conn(queries::artifact_embedded_all).unwrap();
        assert_eq!(stored.get("sha_ars").map(Vec::len), Some(2));
        assert_eq!(
            stored.get("sha_quiet"),
            Some(&vec![]),
            "a jar that nests nothing is recorded as read"
        );

        // the next harvest does not open it, and carries the recorded list
        ars.embedded_read = false;
        r.with_txn(|c| write_scan(c, &scan_of(vec![ars]), "T1"))
            .unwrap();
        assert_eq!(
            provided(&r),
            vec![("geckolib".to_string(), Some("4.2.1".to_string()))],
            "the per-artifact rewrite brings the edge back from the record"
        );
    }

    // A jar's builds are recorded when this pass read it, and a later pass that
    // did not open it again leaves the record alone. A jar with no build is
    // recorded as read, so a Modrinth pin is not fetched again to find that out.
    #[test]
    fn write_scan_records_builds_and_keeps_them_across_harvests() {
        let r = Registry::open_in_memory().unwrap();
        let mut mei = jar(
            "sha_mei",
            "more_enchantment_info",
            Some("0.4.2"),
            vec!["neoforge".into()],
        );
        mei.builds = Some(vec![BuildFacts {
            loader: "neoforge".into(),
            optional: vec!["preloading_tricks".into()],
            language: Some("klf".into()),
            ..BuildFacts::default()
        }]);
        let mut bare = jar("sha_bare", "bare", Some("1"), vec!["neoforge".into()]);
        bare.builds = Some(vec![]);
        let scan_of = |jars: Vec<JarSeed>| ScanData {
            jars,
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan_of(vec![mei.clone(), bare]), "T0"))
            .unwrap();
        let builds = |sha: &str| r.with_conn(|c| queries::artifact_builds(c, sha)).unwrap();
        assert_eq!(builds("sha_mei")[0].language.as_deref(), Some("klf"));
        assert!(builds("sha_bare").is_empty());
        let read = r.with_conn(queries::artifact_build_shas).unwrap();
        assert!(read.contains("sha_mei") && read.contains("sha_bare"));

        mei.builds = None;
        r.with_txn(|c| write_scan(c, &scan_of(vec![mei]), "T1"))
            .unwrap();
        assert_eq!(builds("sha_mei").len(), 1, "not read this pass, kept");
    }

    // A build recorded before the facts kept their windows is still read, so
    // the check is never left with nothing, and is fetched once more so it is
    // replaced: every gate that decides whether to fetch leaves it out.
    #[test]
    fn a_build_recorded_in_an_older_shape_is_read_again() {
        let r = Registry::open_in_memory().unwrap();
        let mut vc = jar(
            "sha_vc",
            "voicechat",
            Some("2.6.27"),
            vec!["neoforge".into()],
        );
        vc.builds = Some(vec![BuildFacts {
            loader: "neoforge".into(),
            optional: vec!["sound_physics_remastered".into()],
            ..BuildFacts::default()
        }]);
        let scan = ScanData {
            jars: vec![vc],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        let read = || r.with_conn(queries::artifact_build_shas).unwrap();
        assert!(read().contains("sha_vc"), "written now: current");

        r.with_conn_mut(|c| {
            c.execute("UPDATE artifact_build SET facts_rev = 0", [])?;
            Ok(())
        })
        .unwrap();
        assert!(
            !read().contains("sha_vc"),
            "an older shape is fetched again"
        );
        let kept = r
            .with_conn(|c| queries::artifact_builds(c, "sha_vc"))
            .unwrap();
        assert_eq!(kept.len(), 1, "and still read until it is replaced");
    }

    // What a build declares about its dependencies' versions, and about its
    // own: the windows on required and optional alike, and the version with
    // its gradle placeholder left out rather than recorded as text.
    #[test]
    fn a_build_keeps_its_windows_and_its_own_version() {
        let meta = modmeta::parse_mods_toml(
            r#"
            modLoader="javafml"
            loaderVersion="*"
            [[mods]]
            modId="voicechat"
            version="1.21.1-2.6.27"
            [[dependencies.voicechat]]
            modId="sound_physics_remastered"
            type="optional"
            versionRange="[1.21.1-1.5.2,)"
            [[dependencies.voicechat]]
            modId="cloth_config"
            type="optional"
            versionRange="*"
            [[dependencies.voicechat]]
            modId="somelib"
            type="required"
            versionRange="[2.0,)"
            [[dependencies.voicechat]]
            modId="badmod"
            type="incompatible"
            versionRange="[1.0,)"
            "#,
        );
        let b = build_of(
            Some("neoforge"),
            &meta,
            &bytecode::JarBytecode::default(),
            &[],
        )
        .unwrap();
        assert_eq!(b.version.as_deref(), Some("1.21.1-2.6.27"));
        assert_eq!(
            b.windows
                .get("sound_physics_remastered")
                .map(String::as_str),
            Some("[1.21.1-1.5.2,)")
        );
        assert_eq!(b.windows.get("somelib").map(String::as_str), Some("[2.0,)"));
        assert!(
            !b.windows.contains_key("cloth_config"),
            "any version is no window"
        );
        assert!(
            !b.windows.contains_key("badmod"),
            "a conflict is not a dependency"
        );

        let mut placeholder = meta.clone();
        placeholder.version = Some("${file.jarVersion}".into());
        let b = build_of(
            Some("neoforge"),
            &placeholder,
            &bytecode::JarBytecode::default(),
            &[],
        )
        .unwrap();
        assert_eq!(b.version, None);
    }

    // #1: two distinct jars of one mod with no version metadata both become
    // version='unknown'; the old UNIQUE(mod_id, version, target) crashed the
    // harvest on the second. sha1 is the only identity now.
    #[test]
    fn write_scan_allows_two_unversioned_jars_of_one_mod() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![
                jar("sha_x", "dup", None, vec!["forge".into()]),
                jar("sha_y", "dup", None, vec!["forge".into()]),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let rep = r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        assert_eq!(rep.mods, 1, "same modid -> one identity");
        assert_eq!(rep.mod_versions, 2, "two distinct jars are two artifacts");
        r.with_conn(|c| {
            // both reachable as two versions of the one mod
            assert_eq!(queries::versions_of_mod(c, "modid", "dup")?.len(), 2);
            Ok(())
        })
        .unwrap();
    }

    // #2: a jar published for several loaders records every target; an empty
    // loader set falls back to 'any'; a re-harvest replaces the set, not appends.
    #[test]
    fn write_scan_records_target_set_with_any_fallback_and_replace() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![
                jar(
                    "sha_multi",
                    "multi",
                    Some("1"),
                    vec!["forge".into(), "fabric".into()],
                ),
                jar("sha_any", "tweak", Some("1"), vec![]),
            ],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let mut multi = queries::versions_of_mod(c, "modid", "multi")?[0]
                .targets
                .clone();
            multi.sort();
            assert_eq!(multi, vec!["fabric".to_string(), "forge".to_string()]);
            let tweak = queries::versions_of_mod(c, "modid", "tweak")?;
            assert_eq!(tweak[0].targets, vec!["any".to_string()], "empty -> any");
            Ok(())
        })
        .unwrap();

        // upstream dropped fabric support: the set shrinks, doesn't accumulate
        let scan2 = ScanData {
            jars: vec![jar("sha_multi", "multi", Some("1"), vec!["forge".into()])],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan2, "T1")).unwrap();
        r.with_conn(|c| {
            let multi = queries::versions_of_mod(c, "modid", "multi")?;
            assert_eq!(multi[0].targets, vec!["forge".to_string()], "set replaced");
            Ok(())
        })
        .unwrap();
    }

    // an authored artifact keeps its hand-set targets even when a re-harvest
    // reports a different loader set (the precious skip in set_mod_version_targets)
    #[test]
    fn write_scan_preserves_authored_targets() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![jar(
                "sha_p",
                "pmod",
                Some("1"),
                vec!["forge".into(), "fabric".into()],
            )],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_txn(|c| {
            c.execute(
                "UPDATE mod_version SET source = 'authored' WHERE sha1 = 'sha_p'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // re-harvest now sees only forge upstream; the authored targets must hold
        let scan2 = ScanData {
            jars: vec![jar("sha_p", "pmod", Some("1"), vec!["forge".into()])],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan2, "T1")).unwrap();
        r.with_conn(|c| {
            let mut t = queries::versions_of_mod(c, "modid", "pmod")?[0]
                .targets
                .clone();
            t.sort();
            assert_eq!(
                t,
                vec!["fabric".to_string(), "forge".to_string()],
                "authored targets survive re-harvest"
            );
            Ok(())
        })
        .unwrap();
    }

    // The Modrinth environment flags land on the mods row through the project
    // alias, refresh when upstream changes them, survive a flagless re-scan,
    // reach a self-host-linked provider in the same run, and never touch an
    // authored row.
    #[test]
    fn write_scan_records_and_refreshes_env_flags() {
        let r = Registry::open_in_memory().unwrap();
        let mut a = jar("sha_env", "envmod", Some("1"), vec!["forge".into()]);
        a.project_id = Some("PROJ_ENV".into());
        let scan_with = |envs: &[(&str, &str, &str)]| ScanData {
            jars: vec![a.clone()],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: envs
                .iter()
                .map(|(p, c, s)| (p.to_string(), (c.to_string(), s.to_string())))
                .collect(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        let env = |r: &Registry| -> (Option<String>, Option<String>) {
            r.with_conn(|c| {
                Ok(c.query_row(
                    "SELECT client_env, server_env FROM mods LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap()
        };

        let s0 = scan_with(&[("PROJ_ENV", "required", "unsupported")]);
        r.with_txn(|c| write_scan(c, &s0, "T0")).unwrap();
        assert_eq!(
            env(&r),
            (Some("required".into()), Some("unsupported".into()))
        );

        // upstream corrected the flags -> refreshed
        let s1 = scan_with(&[("PROJ_ENV", "optional", "optional")]);
        r.with_txn(|c| write_scan(c, &s1, "T1")).unwrap();
        assert_eq!(env(&r), (Some("optional".into()), Some("optional".into())));

        // a scan that could not reach Modrinth (no env objects) keeps the known ones
        let s2 = scan_with(&[]);
        r.with_txn(|c| write_scan(c, &s2, "T2")).unwrap();
        assert_eq!(env(&r), (Some("optional".into()), Some("optional".into())));

        // an authored mods row is precious: the flags do not move
        r.with_txn(|c| {
            c.execute("UPDATE mods SET source = 'authored'", [])?;
            Ok(())
        })
        .unwrap();
        let s3 = scan_with(&[("PROJ_ENV", "unsupported", "required")]);
        r.with_txn(|c| write_scan(c, &s3, "T3")).unwrap();
        assert_eq!(
            env(&r),
            (Some("optional".into()), Some("optional".into())),
            "authored row untouched"
        );
    }

    // A self-hosted provider that acquires its project alias through the slug
    // bridge gets that project's env flags in the same write_scan run.
    #[test]
    fn selfhost_link_applies_env_flags_in_the_same_run() {
        let r = Registry::open_in_memory().unwrap();
        let scan = ScanData {
            jars: vec![jar(
                "sha_arl",
                "autoreglib",
                Some("1"),
                vec!["forge".into()],
            )],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: HashMap::from([("NvZ9ZhwE".to_string(), "autoreglib".to_string())]),
            project_envs: HashMap::from([(
                "NvZ9ZhwE".to_string(),
                ("required".to_string(), "required".to_string()),
            )]),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let (client, server): (Option<String>, Option<String>) = c.query_row(
                "SELECT client_env, server_env FROM mods LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                (client.as_deref(), server.as_deref()),
                (Some("required"), Some("required")),
                "the dep project's flags land on the linked self-hosted mod"
            );
            Ok(())
        })
        .unwrap();
    }

    // A Modrinth channel lands on the release, and the provisional 'unknown'
    // release upsert_mod_version created is pruned once the file moves.
    #[test]
    fn write_scan_applies_channel_and_prunes_empty_release() {
        let r = Registry::open_in_memory().unwrap();
        let mut a = jar("sha_beta", "betamod", Some("0.9"), vec!["forge".into()]);
        a.channel = Some("beta".into());
        let scan = ScanData {
            jars: vec![a],
            packs: vec![],
            curseforge: HashMap::new(),
            modrinth_modids_learned: 0,
            dep_project_slugs: Default::default(),
            project_envs: Default::default(),
            github: Vec::new(),
            modrinth_leg_ok: true,
        };
        r.with_txn(|c| write_scan(c, &scan, "T0")).unwrap();
        r.with_conn(|c| {
            let mid = queries::mod_id_for_alias(c, "modid", "betamod")?.unwrap();
            let rels = queries::releases_of_mod_by_id(c, mid)?;
            assert_eq!(rels.len(), 1);
            assert_eq!(rels[0].channel, "beta");
            let total: i64 = c.query_row("SELECT count(*) FROM mod_release", [], |r| r.get(0))?;
            assert_eq!(total, 1, "no empty leftover release");
            Ok(())
        })
        .unwrap();
    }

    /// Routes a stand-in Modrinth serves: a path prefix and the body for it.
    type Routes = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;
    /// How many times each route was asked for.
    type Hits = Arc<std::sync::Mutex<HashMap<String, usize>>>;

    /// A Modrinth stand-in serving fixed bodies by path prefix and counting the
    /// requests per route. The routes are filled after it is listening, because
    /// a version object names the url of its own file and that url is this
    /// server's.
    async fn stub_modrinth() -> (String, Routes, Hits) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes: Routes = Arc::default();
        let hits: Hits = Arc::default();
        let (served, counted) = (routes.clone(), hits.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (served, counted) = (served.clone(), counted.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or_default();
                    let hit = served
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(p, _)| path.starts_with(p.as_str()))
                        .cloned();
                    let resp = match hit {
                        Some((route, body)) => {
                            *counted.lock().unwrap().entry(route).or_default() += 1;
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(&body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = sock.write_all(&resp).await;
                });
            }
        });
        (base, routes, hits)
    }

    // A pack that has never been built. Its cached mod requires the modid
    // `playeranimator`, which the pack ships as a Modrinth pin; no manifest names
    // that pin yet, so while the harvest learned Modrinth pins only from builds
    // the requirement read as missing and the first build was refused over a mod
    // the pack carried.
    #[tokio::test]
    async fn a_modrinth_pin_is_read_before_the_pack_is_ever_built() {
        use super::super::classfile::fixtures::jar;
        use crate::domain::{DeclaredMod, LoaderSpec, PackConfig, SourceDecl};

        let lib = jar(&[(
            "META-INF/mods.toml",
            b"[[mods]]\nmodId=\"playeranimator\"\nversion=\"1.0.2-rc1\"",
        )]);
        let host = jar(&[(
            "META-INF/mods.toml",
            b"[[mods]]\nmodId=\"hostmod\"\n[[dependencies.hostmod]]\nmodId=\"playeranimator\"\nmandatory=true\nversionRange=\"1.0.2\"",
        )]);
        let (lib_sha, host_sha) = (sha1_of(&lib), sha1_of(&host));

        let (base, routes, hits) = stub_modrinth().await;
        let version = format!(
            r#"{{"id":"VER_LIB","project_id":"PROJ_LIB","name":"n","version_number":"1.0.2-rc1",
               "version_type":"release","game_versions":["1.20.1"],"loaders":["forge"],
               "files":[{{"hashes":{{"sha1":"{lib_sha}"}},"url":"{base}/files/lib.jar",
                 "filename":"lib.jar","primary":true,"size":{}}}],"dependencies":[]}}"#,
            lib.len()
        );
        routes.lock().unwrap().extend([
            (
                "/v2/versions".to_string(),
                format!("[{version}]").into_bytes(),
            ),
            (
                "/v2/version_files".to_string(),
                format!(r#"{{"{lib_sha}":{version}}}"#).into_bytes(),
            ),
            ("/v2/projects".to_string(), b"[]".to_vec()),
            ("/files/lib.jar".to_string(), lib.clone()),
        ]);
        let modrinth = Modrinth::with_base(&base).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().to_path_buf());
        storage.save_cache_jar(&host_sha, &host).await.unwrap();
        let row = |filename: &str, source: SourceDecl| DeclaredMod {
            filename: filename.into(),
            default_enabled: true,
            source,
            display: None,
            slug: None,
            pulled: false,
        };
        let cfg = PackConfig {
            pack_id: "unbuilt".into(),
            display_name: "unbuilt".into(),
            tagline: String::new(),
            minecraft_version: "1.20.1".into(),
            loader: LoaderSpec {
                name: "forge".into(),
                version: "47.2.0".into(),
            },
            java_major: 17,
            version: None,
            tags: vec![],
            featured: false,
            mods: vec![
                row(
                    "hostmod.jar",
                    SourceDecl::SmrtCache {
                        sha1: host_sha.clone(),
                    },
                ),
                row(
                    "lib.jar",
                    SourceDecl::Modrinth {
                        project_id: "PROJ_LIB".into(),
                        version_id: "VER_LIB".into(),
                    },
                ),
            ],
            assets: vec![],
            auth: None,
            pack_meta: Default::default(),
            owner: crate::domain::pack::default_owner(),
            tier: crate::domain::pack::default_tier(),
            visibility: crate::domain::pack::default_visibility(),
            fork_of: None,
        };
        storage.save_pack_config("unbuilt", &cfg).await.unwrap();
        let registry = Arc::new(Registry::open_in_memory().unwrap());

        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        let report = registry
            .with_conn(|c| super::super::resolve_pack(c, &cfg))
            .unwrap();
        assert!(
            report.missing.is_empty(),
            "the pin is read, so the modid it declares answers the requirement: {:?}",
            report.missing.iter().map(|m| &m.target).collect::<Vec<_>>()
        );
        registry
            .with_conn(|c| {
                assert_eq!(
                    queries::modrinth_version_files(c)?.get("VER_LIB"),
                    Some(&(lib_sha.clone(), lib.len() as i64)),
                    "and the file it names is recorded under the version"
                );
                Ok(())
            })
            .unwrap();

        // the next harvest keeps the pin in its scan without asking again
        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        let asked = |route: &str| hits.lock().unwrap().get(route).copied().unwrap_or(0);
        assert_eq!(
            asked("/v2/versions"),
            1,
            "a recorded version is not looked up twice"
        );
        assert_eq!(asked("/files/lib.jar"), 1, "nor is its jar fetched twice");
        let report = registry
            .with_conn(|c| super::super::resolve_pack(c, &cfg))
            .unwrap();
        assert!(
            report.missing.is_empty(),
            "still answered on the second run"
        );
    }

    // A library the pack carries only inside a Modrinth pin. Its bytes never
    // touch the cache, so the harvest fetches the pin once to read what it
    // embeds, and the requirement is met by the embedded copy rather than read
    // as missing. A mirror that learned the pin's modid before embedded mods
    // were read fetches it exactly once more, and then never again.
    #[tokio::test]
    async fn a_modrinth_pin_is_read_once_for_what_it_embeds() {
        use super::super::classfile::fixtures::jar;
        use crate::domain::{DeclaredMod, LoaderSpec, PackConfig, SourceDecl};

        let gecko = jar(&[(
            "META-INF/mods.toml",
            b"[[mods]]\nmodId=\"geckolib\"\nversion=\"4.2.1\"",
        )]);
        let carrier = jar(&[
            (
                "META-INF/mods.toml",
                b"[[mods]]\nmodId=\"ars_nouveau\"\nversion=\"4.2.4\"",
            ),
            (
                "META-INF/jarjar/metadata.json",
                br#"{"jars":[{"version":{"artifactVersion":"4.2.1"},"path":"META-INF/jarjar/geckolib.jar"}]}"#,
            ),
            ("META-INF/jarjar/geckolib.jar", &gecko),
        ]);
        let host = jar(&[(
            "META-INF/mods.toml",
            b"[[mods]]\nmodId=\"occultism\"\n[[dependencies.occultism]]\nmodId=\"geckolib\"\nmandatory=true\nversionRange=\"[4.0,)\"",
        )]);
        let (carrier_sha, host_sha) = (sha1_of(&carrier), sha1_of(&host));

        let (base, routes, hits) = stub_modrinth().await;
        let version = format!(
            r#"{{"id":"VER_ARS","project_id":"PROJ_ARS","name":"n","version_number":"4.2.4",
               "version_type":"release","game_versions":["1.20.1"],"loaders":["forge"],
               "files":[{{"hashes":{{"sha1":"{carrier_sha}"}},"url":"{base}/files/ars.jar",
                 "filename":"ars.jar","primary":true,"size":{}}}],"dependencies":[]}}"#,
            carrier.len()
        );
        routes.lock().unwrap().extend([
            (
                "/v2/versions".to_string(),
                format!("[{version}]").into_bytes(),
            ),
            (
                "/v2/version_files".to_string(),
                format!(r#"{{"{carrier_sha}":{version}}}"#).into_bytes(),
            ),
            ("/v2/projects".to_string(), b"[]".to_vec()),
            ("/files/ars.jar".to_string(), carrier.clone()),
        ]);
        let modrinth = Modrinth::with_base(&base).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().to_path_buf());
        storage.save_cache_jar(&host_sha, &host).await.unwrap();
        let row = |filename: &str, source: SourceDecl| DeclaredMod {
            filename: filename.into(),
            default_enabled: true,
            source,
            display: None,
            slug: None,
            pulled: false,
        };
        let cfg = PackConfig {
            pack_id: "embedding".into(),
            display_name: "embedding".into(),
            tagline: String::new(),
            minecraft_version: "1.20.1".into(),
            loader: LoaderSpec {
                name: "forge".into(),
                version: "47.2.0".into(),
            },
            java_major: 17,
            version: None,
            tags: vec![],
            featured: false,
            mods: vec![
                row(
                    "occultism.jar",
                    SourceDecl::SmrtCache {
                        sha1: host_sha.clone(),
                    },
                ),
                row(
                    "ars.jar",
                    SourceDecl::Modrinth {
                        project_id: "PROJ_ARS".into(),
                        version_id: "VER_ARS".into(),
                    },
                ),
            ],
            assets: vec![],
            auth: None,
            pack_meta: Default::default(),
            owner: crate::domain::pack::default_owner(),
            tier: crate::domain::pack::default_tier(),
            visibility: crate::domain::pack::default_visibility(),
            fork_of: None,
        };
        storage.save_pack_config("embedding", &cfg).await.unwrap();
        let registry = Arc::new(Registry::open_in_memory().unwrap());
        let fetched = || {
            hits.lock()
                .unwrap()
                .get("/files/ars.jar")
                .copied()
                .unwrap_or(0)
        };
        let missing = || {
            registry
                .with_conn(|c| super::super::resolve_pack(c, &cfg))
                .unwrap()
                .missing
                .into_iter()
                .map(|m| m.target)
                .collect::<Vec<_>>()
        };

        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        assert_eq!(fetched(), 1);
        assert!(
            missing().is_empty(),
            "the embedded copy answers geckolib: {:?}",
            missing()
        );

        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        assert_eq!(fetched(), 1, "read once per artifact, not per harvest");
        assert!(missing().is_empty(), "and still answered from the record");

        // a mirror that knew the modid before embedded mods were read
        registry
            .with_conn_mut(|c| {
                c.execute("DELETE FROM artifact_embedded", [])?;
                Ok(())
            })
            .unwrap();
        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        assert_eq!(fetched(), 2, "fetched once more to read what it embeds");
        run_harvest(&storage, &modrinth, None, registry.clone())
            .await
            .unwrap();
        assert_eq!(fetched(), 2);
        assert!(missing().is_empty());
    }
}
