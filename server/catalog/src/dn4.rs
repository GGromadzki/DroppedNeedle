//! DN 4.0 entity layer: acceptance classification over locations.
//!
//! The desired release group is the intent; a local file (or provider
//! link) is only a location that may or may not satisfy it. Playback
//! stays local-first and separate: this module only decides whether a
//! location counts as fulfilling the intent at a policy level, which is
//! what the rebuild/replace work queues consume.

use axum::{Json, extract::State};
use droppedneedle_auth::User;
use droppedneedle_kernel::db::{DbError, Lane};
use droppedneedle_kernel::error::ApiError;
use droppedneedle_kernel::extract::ValidJson;
use droppedneedle_kernel::mount::{Routes, routes};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::local::LibraryDeps;
use crate::local::services::LibraryFailure;
use crate::local::stores::StoreError;

/// How good a location must be to count as fulfilling the intent, per
/// acceptance level (1 = strictest, 4 = placeholder counts).
#[must_use]
pub const fn threshold(level: u32) -> u16 {
    match level {
        1 => 80,
        2 => 60,
        3 => 40,
        4 => 10,
        _ => 60,
    }
}

/// Quality rank of one audio file, 0..=100. Mirrors the sidecar core
/// (`dn4/app.py:format_rank`) so both implementations agree.
#[must_use]
pub fn format_rank(
    format: &str,
    bitrate: Option<i64>,
    sample_rate: Option<i64>,
    bit_depth: Option<i64>,
) -> u16 {
    let bitrate = bitrate.unwrap_or(0) as u64;
    match format.to_ascii_lowercase().as_str() {
        "flac" => {
            if bit_depth.unwrap_or(0) >= 24 || sample_rate.unwrap_or(0) > 48_000 {
                95
            } else {
                85
            }
        }
        "alac" | "ape" | "wav" | "wv" => 82,
        "mp3" => {
            if bitrate >= 320_000 {
                65
            } else if bitrate >= 256_000 {
                55
            } else if bitrate > 0 {
                40
            } else {
                35
            }
        }
        "m4a" | "aac" => {
            if bitrate >= 256_000 {
                60
            } else {
                40
            }
        }
        "ogg" | "opus" => {
            if bitrate >= 192_000 {
                62
            } else {
                42
            }
        }
        _ => 30,
    }
}

/// Fulfilment of one desired track by its best location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fulfillment {
    /// No location at all.
    Missing,
    /// Something playable exists, but it is below every bar (weak match).
    Placeholder,
    /// A real recording, still below this level's bar: replace when possible.
    Fallback,
    /// Meets this level's bar.
    Fulfilled,
}

/// Classify the best location score at a policy level.
#[must_use]
pub const fn classify(best_score: Option<u16>, level: u32) -> Fulfillment {
    let Some(score) = best_score else {
        return Fulfillment::Missing;
    };
    if score >= threshold(level) {
        Fulfillment::Fulfilled
    } else if score >= 40 {
        Fulfillment::Fallback
    } else {
        Fulfillment::Placeholder
    }
}

#[cfg(test)]
mod tests {
    use super::{Fulfillment, classify, format_rank, threshold};

    #[test]
    fn thresholds_are_the_four_levels() {
        assert_eq!(threshold(1), 80);
        assert_eq!(threshold(2), 60);
        assert_eq!(threshold(3), 40);
        assert_eq!(threshold(4), 10);
        assert_eq!(threshold(99), 60);
    }

    #[test]
    fn classify_states() {
        assert_eq!(classify(None, 2), Fulfillment::Missing);
        assert_eq!(classify(Some(85), 1), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(55), 2), Fulfillment::Fallback);
        assert_eq!(classify(Some(55), 3), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(10), 4), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(10), 2), Fulfillment::Placeholder);
    }

    #[test]
    fn format_ranks() {
        assert_eq!(format_rank("flac", None, Some(44_100), Some(16)), 85);
        assert_eq!(format_rank("FLAC", None, Some(96_000), Some(24)), 95);
        assert_eq!(format_rank("mp3", Some(320_000), None, None), 65);
        assert_eq!(format_rank("mp3", Some(128_000), None, None), 40);
        assert_eq!(format_rank("unknown", None, None, None), 30);
    }
}

// ---------------------------------------------------------------- desired + policies API

/// One desired release group as stored.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DesiredRow {
    /// MusicBrainz release-group MBID.
    pub rg_mbid: String,
    /// Pinned exact release MBID, when the user chose an edition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_release_mbid: Option<String>,
    /// Fulfilment preference: offline, link, or either.
    pub mode: String,
    /// Creation stamp, epoch ms.
    pub created_at: i64,
    /// Last update stamp, epoch ms.
    pub updated_at: i64,
}

/// Body for creating/updating a desired release group.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DesiredBody {
    /// MusicBrainz release-group MBID.
    pub rg_mbid: String,
    /// Optional exact release to pin.
    #[serde(default)]
    pub pinned_release_mbid: Option<String>,
    /// offline (default), link, or either.
    #[serde(default)]
    pub mode: Option<String>,
}

/// One acceptance policy row.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PolicyRow {
    /// global, artist, or release_group.
    pub scope_kind: String,
    /// MBID the scope applies to; empty for global.
    pub scope_id: String,
    /// Acceptance level 1 (strictest) .. 4 (placeholder counts).
    pub level: i64,
    /// offline, link, or either; absent inherits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Quality cap label (e.g. "flac16"); absent inherits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality_cap: Option<String>,
}

/// Body for creating/updating a policy.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PolicyBody {
    /// global, artist, or release_group.
    pub scope_kind: String,
    /// MBID the scope applies to; empty for global.
    #[serde(default)]
    pub scope_id: String,
    /// Acceptance level 1..4.
    pub level: i64,
    /// offline, link, or either.
    #[serde(default)]
    pub mode: Option<String>,
    /// Quality cap label.
    #[serde(default)]
    pub quality_cap: Option<String>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn read_desired(deps: &LibraryDeps) -> Result<Vec<DesiredRow>, LibraryFailure> {
    deps.catalog
        .db()
        .read_blocking("dn4.desired.list", |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT rg_mbid, pinned_release_mbid, mode, created_at, updated_at                      FROM dn4_desired_release_groups ORDER BY rg_mbid",
                )
                .map_err(DbError::from)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(DesiredRow {
                        rg_mbid: row.get(0)?,
                        pinned_release_mbid: row.get(1)?,
                        mode: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                })
                .map_err(DbError::from)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(DbError::from)?);
            }
            Ok(out)
        })
        .map_err(|e| LibraryFailure::from(StoreError::db("dn4.desired.list", e)))
}

fn upsert_desired(
    deps: &LibraryDeps,
    body: &DesiredBody,
) -> Result<DesiredRow, LibraryFailure> {
    let rg = body.rg_mbid.trim().to_owned();
    if rg.is_empty() {
        return Err(LibraryFailure::InvalidInput(
            "rg_mbid must not be empty".into(),
        ));
    }
    let mode = body.mode.as_deref().unwrap_or("offline");
    if !matches!(mode, "offline" | "link" | "either") {
        return Err(LibraryFailure::InvalidInput(
            "mode must be offline, link, or either".into(),
        ));
    }
    let pinned = body.pinned_release_mbid.clone().filter(|v| !v.trim().is_empty());
    let at = now_ms();
    deps.catalog
        .db()
        .write_blocking(Lane::Foreground, "dn4.desired.set", |tx| {
            tx.execute(
                "INSERT INTO dn4_desired_release_groups                  (rg_mbid, pinned_release_mbid, mode, created_at, updated_at)                  VALUES (?1, ?2, ?3, ?4, ?4)                  ON CONFLICT(rg_mbid) DO UPDATE SET                  pinned_release_mbid = excluded.pinned_release_mbid,                  mode = excluded.mode, updated_at = excluded.updated_at",
                params![rg, pinned, mode, at],
            )
            .map_err(DbError::from)?;
            Ok(())
        })
        .map_err(|e| LibraryFailure::from(StoreError::db("dn4.desired.set", e)))?;
    read_desired(deps)?
        .into_iter()
        .find(|row| row.rg_mbid == rg)
        .ok_or(LibraryFailure::Internal("desired row vanished after write".into()))
}

fn read_policies(deps: &LibraryDeps) -> Result<Vec<PolicyRow>, LibraryFailure> {
    deps.catalog
        .db()
        .read_blocking("dn4.policies.list", |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT scope_kind, scope_id, level, mode, quality_cap                      FROM dn4_policies ORDER BY scope_kind, scope_id",
                )
                .map_err(DbError::from)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(PolicyRow {
                        scope_kind: row.get(0)?,
                        scope_id: row.get(1)?,
                        level: row.get(2)?,
                        mode: row.get(3)?,
                        quality_cap: row.get(4)?,
                    })
                })
                .map_err(DbError::from)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(DbError::from)?);
            }
            Ok(out)
        })
        .map_err(|e| LibraryFailure::from(StoreError::db("dn4.policies.list", e)))
}

fn upsert_policy(deps: &LibraryDeps, body: &PolicyBody) -> Result<PolicyRow, LibraryFailure> {
    if !matches!(body.scope_kind.as_str(), "global" | "artist" | "release_group") {
        return Err(LibraryFailure::InvalidInput(
            "scope_kind must be global, artist, or release_group".into(),
        ));
    }
    if !(1..=4).contains(&body.level) {
        return Err(LibraryFailure::InvalidInput("level must be 1..=4".into()));
    }
    if let Some(mode) = body.mode.as_deref()
        && !matches!(mode, "offline" | "link" | "either")
    {
        return Err(LibraryFailure::InvalidInput(
            "mode must be offline, link, or either".into(),
        ));
    }
    let scope_id = if body.scope_kind == "global" {
        String::new()
    } else {
        body.scope_id.trim().to_owned()
    };
    if body.scope_kind != "global" && scope_id.is_empty() {
        return Err(LibraryFailure::InvalidInput(
            "scope_id is required unless scope_kind is global".into(),
        ));
    }
    let at = now_ms();
    deps.catalog
        .db()
        .write_blocking(Lane::Foreground, "dn4.policy.set", |tx| {
            tx.execute(
                "INSERT INTO dn4_policies (scope_kind, scope_id, level, mode, quality_cap, updated_at)                  VALUES (?1, ?2, ?3, ?4, ?5, ?6)                  ON CONFLICT(scope_kind, scope_id) DO UPDATE SET                  level = excluded.level, mode = excluded.mode,                  quality_cap = excluded.quality_cap, updated_at = excluded.updated_at",
                params![
                    body.scope_kind,
                    scope_id,
                    body.level,
                    body.mode,
                    body.quality_cap,
                    at
                ],
            )
            .map_err(DbError::from)?;
            Ok(())
        })
        .map_err(|e| LibraryFailure::from(StoreError::db("dn4.policy.set", e)))?;
    read_policies(deps)?
        .into_iter()
        .find(|row| row.scope_kind == body.scope_kind && row.scope_id == scope_id)
        .ok_or(LibraryFailure::Internal("policy row vanished after write".into()))
}

/// DN4 desired release groups, for any signed-in user.
#[utoipa::path(
    get,
    tag = "dn4",
    path = "/api/v3/dn4/desired",
    responses(
        (status = 200, description = "Desired release groups", body = [DesiredRow]),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn list_desired(
    State(deps): State<LibraryDeps>,
    _user: User,
) -> Result<Json<Vec<DesiredRow>>, ApiError> {
    Ok(Json(read_desired(&deps)?))
}

/// Add or update a desired release group (optionally pinning an edition).
#[utoipa::path(
    post,
    tag = "dn4",
    path = "/api/v3/dn4/desired",
    request_body = DesiredBody,
    responses(
        (status = 200, description = "The desired row as stored", body = DesiredRow),
        (status = 400, description = "Invalid input (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn set_desired(
    State(deps): State<LibraryDeps>,
    _user: User,
    ValidJson(body): ValidJson<DesiredBody>,
) -> Result<Json<DesiredRow>, ApiError> {
    Ok(Json(upsert_desired(&deps, &body)?))
}

/// DN4 acceptance policies, for any signed-in user.
#[utoipa::path(
    get,
    tag = "dn4",
    path = "/api/v3/dn4/policies",
    responses(
        (status = 200, description = "Acceptance policies", body = [PolicyRow]),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn list_policies(
    State(deps): State<LibraryDeps>,
    _user: User,
) -> Result<Json<Vec<PolicyRow>>, ApiError> {
    Ok(Json(read_policies(&deps)?))
}

/// Add or update an acceptance policy.
#[utoipa::path(
    post,
    tag = "dn4",
    path = "/api/v3/dn4/policies",
    request_body = PolicyBody,
    responses(
        (status = 200, description = "The policy as stored", body = PolicyRow),
        (status = 400, description = "Invalid input (INVALID_INPUT)"),
        (status = 401, description = "Not authenticated"),
    )
)]
pub async fn set_policy(
    State(deps): State<LibraryDeps>,
    _user: User,
    ValidJson(body): ValidJson<PolicyBody>,
) -> Result<Json<PolicyRow>, ApiError> {
    Ok(Json(upsert_policy(&deps, &body)?))
}

/// DN4 entity routes over the library deps, for any signed-in user.
pub fn routes() -> Routes<LibraryDeps> {
    Routes::new()
        .user(routes!(list_desired))
        .user(routes!(set_desired))
        .user(routes!(list_policies))
        .user(routes!(set_policy))
}
