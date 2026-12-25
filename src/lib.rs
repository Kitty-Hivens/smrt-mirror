//! smrt mirror: serves pack manifests, server metadata, and self-hosted mod
//! jars to Nexira, and (admin-side) authors packs in place.
//!
//! Layers:
//!   - `domain`    -- data model (wire DTOs, pack config, version rules), no I/O
//!   - `storage`   -- persistence over the on-disk storage tree
//!   - `authoring` -- the build / bootstrap / enrich pipeline (service)
//!   - `http`      -- the public read API + admin write API (controllers)
//!
//! Plus `downloads` (how often a build was asked for), `config` (env) and `state` (shared `AppState`).

pub mod accounts;
pub mod authoring;
pub mod config;
pub mod domain;
pub mod downloads;
pub mod events;
pub mod http;
pub mod jobs;
pub mod registry;
pub mod state;
pub mod storage;
