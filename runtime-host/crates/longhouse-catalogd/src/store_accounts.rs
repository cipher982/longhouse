//! Accounts, device tokens, refresh sessions, notification presence, machine presence/sleeps, and APNs store methods.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::time::{
    device_token_expired, encode_sqlite_datetime, format_python_utc_iso, format_sqlite_naive_utc,
    parse_sqlite_utc,
};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use crate::dto::{user_dto, LIVE_USER_SELECT_COLS as USER_SELECT_COLS};
use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

const DEVICE_TOKEN_LIMIT_PER_OWNER: i64 = 1_000;
const OSS_TRIAL_OWNER_EMAIL: &str = "local@zerg";

/// Constant-time byte comparison mirroring `hmac.compare_digest`.
fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

fn is_oss_trial_owner(provider: Option<&str>, email: &str) -> bool {
    provider == Some("local") && email.eq_ignore_ascii_case(OSS_TRIAL_OWNER_EMAIL)
}

impl CatalogReadStore {
    pub fn authenticate_device(
        &self,
        token_hash: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            let row = conn
                .query_row(
                    "SELECT id, owner_id, device_id, token_hash, created_at, last_used_at, revoked_at \
                     FROM device_tokens WHERE token_hash = ?1 LIMIT 1",
                    [token_hash],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((id, owner_id, device_id, stored_hash, created_at, last_used_at, revoked_at)) =
                row
            else {
                let _ = ct_eq(token_hash, &"0".repeat(64));
                return Ok(json!({ "valid": false, "commit_seq": cseq.to_string() }));
            };

            let created_dt = created_at.as_deref().and_then(parse_sqlite_utc);
            let last_used_dt = last_used_at.as_deref().and_then(parse_sqlite_utc);
            if !ct_eq(token_hash, &stored_hash)
                || revoked_at.is_some()
                || device_token_expired(created_dt, last_used_dt, now)
            {
                return Ok(json!({ "valid": false, "commit_seq": cseq.to_string() }));
            }

            Ok(json!({
                "valid": true,
                "commit_seq": cseq.to_string(),
                "token": {
                    "id": id,
                    "owner_id": owner_id,
                    "device_id": device_id,
                    "created_at": encode_sqlite_datetime(created_at.as_deref()),
                    "last_used_at": encode_sqlite_datetime(last_used_at.as_deref()),
                    "revoked_at": Value::Null,
                },
            }))
        })
    }

    pub fn get_user(
        &self,
        user_id: i64,
        touch_last_login: bool,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            let sql = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1 LIMIT 1");
            let row = conn
                .query_row(&sql, [user_id], |r| {
                    let last_login: Option<String> = r.get("last_login")?;
                    Ok((last_login, user_dto(r)?))
                })
                .optional()
                .map_err(StoreError::from)?;
            match row {
                None => Ok(json!({
                    "found": false,
                    "changed": false,
                    "touch_due": false,
                    "commit_seq": cseq.to_string(),
                })),
                Some((last_login, dto)) => Ok(json!({
                    "found": true,
                    "changed": false,
                    "touch_due": touch_last_login && last_login.is_none(),
                    "user": dto,
                    "commit_seq": cseq.to_string(),
                })),
            }
        })
    }

    pub fn resolve_device(
        &self,
        token_hash: &str,
        touch_last_used: bool,
        touch_interval_seconds: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            let sql = format!(
                "SELECT u.id, u.email, u.provider, u.provider_user_id, u.cp_user_id, \
                        u.email_verified, u.is_active, u.role, u.display_name, u.avatar_url, \
                        u.prefs, u.context, u.last_login, u.created_at, u.updated_at, \
                        t.id AS device_token_id, t.owner_id AS device_owner_id, \
                        t.device_id AS device_id, t.token_hash AS device_token_hash, \
                        t.created_at AS device_created_at, t.last_used_at AS device_last_used_at \
                 FROM device_tokens t \
                 INNER JOIN users u ON t.owner_id = u.id \
                 WHERE t.token_hash = ?1 AND t.revoked_at IS NULL AND u.is_active = 1 \
                 LIMIT 1"
            );
            let row = conn
                .query_row(&sql, [token_hash], |r| {
                    Ok((
                        r.get::<_, String>("device_token_id")?,
                        r.get::<_, i64>("device_owner_id")?,
                        r.get::<_, String>("device_id")?,
                        r.get::<_, String>("device_token_hash")?,
                        r.get::<_, Option<String>>("device_created_at")?,
                        r.get::<_, Option<String>>("device_last_used_at")?,
                        user_dto(r)?,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            let Some((tok_id, tok_owner_id, dev_id, stored_hash, dev_created, dev_last_used, u_dto)) =
                row
            else {
                let _ = ct_eq(token_hash, &"0".repeat(64));
                return Ok(json!({
                    "valid": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };

            let created_dt = dev_created.as_deref().and_then(parse_sqlite_utc);
            let last_used_dt = dev_last_used.as_deref().and_then(parse_sqlite_utc);
            if !ct_eq(token_hash, &stored_hash)
                || device_token_expired(created_dt, last_used_dt, now)
            {
                return Ok(json!({
                    "valid": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let touch_due = touch_last_used
                && match last_used_dt {
                    None => true,
                    Some(lu) => (now - lu).num_milliseconds() >= touch_interval_seconds * 1_000,
                };

            Ok(json!({
                "valid": true,
                "changed": false,
                "touch_due": touch_due,
                "device_token_id": tok_id,
                "token": {
                    "id": tok_id,
                    "owner_id": tok_owner_id,
                    "device_id": dev_id,
                    "created_at": encode_sqlite_datetime(dev_created.as_deref()),
                    "last_used_at": encode_sqlite_datetime(dev_last_used.as_deref()),
                    "revoked_at": Value::Null,
                },
                "user": u_dto,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn recent_visible_web_presence(
        &self,
        owner_id: i64,
        threshold: DateTime<Utc>,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let threshold_ts = format_sqlite_naive_utc(threshold);
        self.with_snapshot(deadline_mono_ns, |conn| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT id FROM notification_client_presence \
                     WHERE owner_id = ?1 AND client_type = 'web' AND visible = 1 AND last_seen_at >= ?2 \
                     LIMIT 1",
                    params![owner_id, threshold_ts],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            Ok(json!({
                "visible": found.is_some(),
                "commit_seq": cseq.to_string(),
            }))
        })
    }
}

impl CatalogWriteStore {
    pub fn touch_user_login(&mut self, user_id: i64) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let updated = conn
                .execute(
                    "UPDATE users SET last_login = ?1, updated_at = ?1 WHERE id = ?2 AND last_login IS NULL",
                    params![ts, user_id],
                )
                .map_err(StoreError::from)?;
            if updated == 0 {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
            }
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            let sql = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");
            let u = conn
                .query_row(&sql, [user_id], user_dto)
                .map_err(StoreError::from)?;
            Ok(json!({
                "changed": true,
                "user": u,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn touch_device_token(
        &mut self,
        token_id: &str,
        touch_interval_seconds: i64,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let cutoff = now - ChronoDuration::seconds(touch_interval_seconds);
        let now_ts = format_sqlite_naive_utc(now);
        let cutoff_ts = format_sqlite_naive_utc(cutoff);
        self.with_write_tx(|conn| {
            let updated = conn
                .execute(
                    "UPDATE device_tokens SET last_used_at = ?1 \
                     WHERE id = ?2 AND revoked_at IS NULL \
                       AND (last_used_at IS NULL OR last_used_at <= ?3)",
                    params![now_ts, token_id, cutoff_ts],
                )
                .map_err(StoreError::from)?;
            if updated == 0 {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
            }
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "changed": true,
                "last_used_at": format_python_utc_iso(now),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn ensure_single_tenant_owner(
        &mut self,
        email: &str,
        provider: &str,
        provider_user_id: Option<&str>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let sql = format!(
                "SELECT {USER_SELECT_COLS} FROM users \
                 WHERE provider != 'service' OR provider IS NULL \
                 ORDER BY id ASC LIMIT 2"
            );
            let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
            let owners = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>("id")?,
                        r.get::<_, String>("email")?,
                        r.get::<_, Option<String>>("provider")?,
                        r.get::<_, String>("role")?,
                        user_dto(r)?,
                    ))
                })
                .map_err(StoreError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;

            if owners.len() > 1 {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "conflict": "multiple_owners", "commit_seq": cseq.to_string() }));
            }

            if let Some((owner_id, owner_email, owner_provider, owner_role, owner_dto)) =
                owners.into_iter().next()
            {
                if !owner_email.eq_ignore_ascii_case(email) {
                    if !is_oss_trial_owner(owner_provider.as_deref(), &owner_email) {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({
                            "conflict": "owner_email_mismatch",
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                    conn.execute(
                        "UPDATE users SET email = ?1, provider = ?2, provider_user_id = ?3, \
                         role = 'ADMIN', updated_at = ?4 WHERE id = ?5",
                        params![email, provider, provider_user_id, ts, owner_id],
                    )
                    .map_err(StoreError::from)?;
                    let commit_seq = Self::advance_commit_seq(conn, now)?;
                    let q = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");
                    let u = conn
                        .query_row(&q, [owner_id], user_dto)
                        .map_err(StoreError::from)?;
                    return Ok(json!({
                        "created": false,
                        "user": u,
                        "commit_seq": commit_seq.to_string(),
                    }));
                }

                if owner_role != "ADMIN" {
                    conn.execute(
                        "UPDATE users SET role = 'ADMIN', updated_at = ?1 WHERE id = ?2",
                        params![ts, owner_id],
                    )
                    .map_err(StoreError::from)?;
                    let commit_seq = Self::advance_commit_seq(conn, now)?;
                    let q = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");
                    let u = conn
                        .query_row(&q, [owner_id], user_dto)
                        .map_err(StoreError::from)?;
                    return Ok(json!({
                        "created": false,
                        "user": u,
                        "commit_seq": commit_seq.to_string(),
                    }));
                }

                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "user": owner_dto,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let user_id: i64 = conn
                .query_row(
                    "INSERT INTO users (\
                        provider, provider_user_id, email, email_verified, is_active, \
                        role, prefs, context, created_at, updated_at\
                     ) VALUES (?1, ?2, ?3, 1, 1, 'ADMIN', '{}', '{}', ?4, ?4) \
                     RETURNING id",
                    params![provider, provider_user_id, email, ts],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            let q = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");
            let u = conn
                .query_row(&q, [user_id], user_dto)
                .map_err(StoreError::from)?;
            Ok(json!({
                "created": true,
                "user": u,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn resolve_cp_user(
        &mut self,
        cp_user_id: i64,
        email: &str,
        email_verified: bool,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        let puid = format!("cp:{cp_user_id}");
        self.with_write_tx(|conn| {
            let select_by_cp = format!("SELECT {USER_SELECT_COLS} FROM users WHERE cp_user_id = ?1 LIMIT 1");
            let select_by_email = format!("SELECT {USER_SELECT_COLS} FROM users WHERE email = ?1 LIMIT 1");
            let select_by_id = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");

            #[allow(clippy::type_complexity)]
            let read_user = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<i64>,
                bool,
                bool,
                Option<String>,
                Option<String>,
                Option<String>,
                Value,
            )> {
                Ok((
                    r.get("id")?,
                    r.get("email")?,
                    r.get("provider")?,
                    r.get("provider_user_id")?,
                    r.get("cp_user_id")?,
                    r.get::<_, Option<i64>>("email_verified")?.unwrap_or(0) != 0,
                    r.get::<_, Option<i64>>("is_active")?.unwrap_or(0) != 0,
                    r.get("display_name")?,
                    r.get("avatar_url")?,
                    r.get("last_login")?,
                    user_dto(r)?,
                ))
            };

            let mut changed = false;
            let existing = conn
                .query_row(&select_by_cp, [cp_user_id], read_user)
                .optional()
                .map_err(StoreError::from)?;

            let user = match existing {
                Some(u) => u,
                None => {
                    let by_email = conn
                        .query_row(&select_by_email, [email], read_user)
                        .optional()
                        .map_err(StoreError::from)?;
                    if let Some(ex) = by_email {
                        if !email_verified {
                            let cseq = Self::current_commit_seq(conn)?;
                            return Ok(json!({
                                "conflict": "email_unverified_link",
                                "commit_seq": cseq.to_string(),
                            }));
                        }
                        if ex.4.is_some() && ex.4 != Some(cp_user_id) {
                            let cseq = Self::current_commit_seq(conn)?;
                            return Ok(json!({
                                "conflict": "account_link_conflict",
                                "commit_seq": cseq.to_string(),
                            }));
                        }
                        ex
                    } else {
                        let uid: i64 = conn
                            .query_row(
                                "INSERT INTO users (\
                                    provider, provider_user_id, email, cp_user_id, email_verified, \
                                    is_active, role, display_name, avatar_url, prefs, context, \
                                    last_login, created_at, updated_at\
                                 ) VALUES ('control-plane', ?1, ?2, ?3, ?4, 1, 'USER', ?5, ?6, '{}', '{}', ?7, ?7, ?7) \
                                 RETURNING id",
                                params![
                                    puid,
                                    email,
                                    cp_user_id,
                                    i64::from(email_verified),
                                    display_name,
                                    avatar_url,
                                    ts,
                                ],
                                |r| r.get(0),
                            )
                            .map_err(StoreError::from)?;
                        changed = true;
                        conn.query_row(&select_by_id, [uid], read_user)
                            .map_err(StoreError::from)?
                    }
                }
            };

            let (uid, cur_email, cur_prov, cur_puid, cur_cp, cur_ev, cur_active, cur_dn, cur_av, cur_ll, cur_dto) = user;

            let new_email = if cur_email != email {
                let coll: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM users WHERE email = ?1 AND id != ?2 LIMIT 1",
                        params![email, uid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if coll.is_none() {
                    email.to_string()
                } else {
                    cur_email.clone()
                }
            } else {
                cur_email.clone()
            };

            let desired_dn = display_name
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| cur_dn.clone());
            let desired_av = avatar_url
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| cur_av.clone());

            let needs_update = cur_cp != Some(cp_user_id)
                || cur_prov.as_deref() != Some("control-plane")
                || cur_puid.as_deref() != Some(&puid)
                || cur_email != new_email
                || cur_dn != desired_dn
                || cur_av != desired_av
                || cur_ev != email_verified
                || !cur_active
                || cur_ll.is_none();

            if needs_update {
                let final_ll = cur_ll.unwrap_or_else(|| ts.clone());
                conn.execute(
                    "UPDATE users \
                     SET cp_user_id = ?1, provider = 'control-plane', provider_user_id = ?2, \
                         email = ?3, display_name = ?4, avatar_url = ?5, email_verified = ?6, \
                         is_active = 1, last_login = ?7, updated_at = ?8 \
                     WHERE id = ?9",
                    params![
                        cp_user_id,
                        puid,
                        new_email,
                        desired_dn,
                        desired_av,
                        i64::from(email_verified),
                        final_ll,
                        ts,
                        uid,
                    ],
                )
                .map_err(StoreError::from)?;
                changed = true;
            }

            if changed {
                let commit_seq = Self::advance_commit_seq(conn, now)?;
                let fresh = conn
                    .query_row(&select_by_id, [uid], user_dto)
                    .map_err(StoreError::from)?;
                Ok(json!({
                    "changed": true,
                    "user": fresh,
                    "commit_seq": commit_seq.to_string(),
                }))
            } else {
                let cseq = Self::current_commit_seq(conn)?;
                Ok(json!({
                    "changed": false,
                    "user": cur_dto,
                    "commit_seq": cseq.to_string(),
                }))
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resolve_local_user(
        &mut self,
        email: &str,
        provider: &str,
        provider_user_id: Option<&str>,
        role: &str,
        adopt_existing: bool,
        require_email_match: bool,
        max_users: Option<i64>,
        promote_role: bool,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let select_by_email = format!("SELECT {USER_SELECT_COLS} FROM users WHERE email = ?1 LIMIT 1");
            let select_by_id = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");

            let by_email = conn
                .query_row(&select_by_email, [email], |r| {
                    Ok((r.get::<_, i64>("id")?, r.get::<_, String>("role")?, user_dto(r)?))
                })
                .optional()
                .map_err(StoreError::from)?;

            let mut adopted = false;
            let (uid, cur_role, cur_dto) = match by_email {
                Some(u) => u,
                None => {
                    let q_first = format!(
                        "SELECT {USER_SELECT_COLS} FROM users \
                         WHERE provider != 'service' OR provider IS NULL \
                         ORDER BY id ASC LIMIT 1"
                    );
                    let existing = conn
                        .query_row(&q_first, [], |r| {
                            Ok((r.get::<_, i64>("id")?, r.get::<_, String>("role")?, user_dto(r)?))
                        })
                        .optional()
                        .map_err(StoreError::from)?;
                    if existing.is_some() && require_email_match {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({
                            "conflict": "owner_email_mismatch",
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                    if let Some(ex) = existing {
                        if adopt_existing {
                            adopted = true;
                            ex
                        } else {
                            if let Some(max_u) = max_users {
                                let cnt: i64 = conn
                                    .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
                                    .map_err(StoreError::from)?;
                                if cnt >= max_u {
                                    let cseq = Self::current_commit_seq(conn)?;
                                    return Ok(json!({
                                        "conflict": "user_limit_reached",
                                        "commit_seq": cseq.to_string(),
                                    }));
                                }
                            }
                            let new_id: i64 = conn
                                .query_row(
                                    "INSERT INTO users (\
                                        provider, provider_user_id, email, email_verified, is_active, \
                                        role, prefs, context, created_at, updated_at\
                                     ) VALUES (?1, ?2, ?3, 1, 1, ?4, '{}', '{}', ?5, ?5) \
                                     RETURNING id",
                                    params![provider, provider_user_id, email, role, ts],
                                    |r| r.get(0),
                                )
                                .map_err(StoreError::from)?;
                            let commit_seq = Self::advance_commit_seq(conn, now)?;
                            let u = conn
                                .query_row(&select_by_id, [new_id], user_dto)
                                .map_err(StoreError::from)?;
                            return Ok(json!({
                                "created": true,
                                "adopted": false,
                                "changed": true,
                                "user": u,
                                "commit_seq": commit_seq.to_string(),
                            }));
                        }
                    } else {
                        if let Some(max_u) = max_users {
                            let cnt: i64 = conn
                                .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
                                .map_err(StoreError::from)?;
                            if cnt >= max_u {
                                let cseq = Self::current_commit_seq(conn)?;
                                return Ok(json!({
                                    "conflict": "user_limit_reached",
                                    "commit_seq": cseq.to_string(),
                                }));
                            }
                        }
                        let new_id: i64 = conn
                            .query_row(
                                "INSERT INTO users (\
                                    provider, provider_user_id, email, email_verified, is_active, \
                                    role, prefs, context, created_at, updated_at\
                                 ) VALUES (?1, ?2, ?3, 1, 1, ?4, '{}', '{}', ?5, ?5) \
                                 RETURNING id",
                                params![provider, provider_user_id, email, role, ts],
                                |r| r.get(0),
                            )
                            .map_err(StoreError::from)?;
                        let commit_seq = Self::advance_commit_seq(conn, now)?;
                        let u = conn
                            .query_row(&select_by_id, [new_id], user_dto)
                            .map_err(StoreError::from)?;
                        return Ok(json!({
                            "created": true,
                            "adopted": false,
                            "changed": true,
                            "user": u,
                            "commit_seq": commit_seq.to_string(),
                        }));
                    }
                }
            };

            let mut changed = false;
            if promote_role && cur_role != role {
                conn.execute(
                    "UPDATE users SET role = ?1, updated_at = ?2 WHERE id = ?3",
                    params![role, ts, uid],
                )
                .map_err(StoreError::from)?;
                changed = true;
            }
            if changed {
                let commit_seq = Self::advance_commit_seq(conn, now)?;
                let fresh = conn
                    .query_row(&select_by_id, [uid], user_dto)
                    .map_err(StoreError::from)?;
                Ok(json!({
                    "created": false,
                    "adopted": adopted,
                    "changed": true,
                    "user": fresh,
                    "commit_seq": commit_seq.to_string(),
                }))
            } else {
                let cseq = Self::current_commit_seq(conn)?;
                Ok(json!({
                    "created": false,
                    "adopted": adopted,
                    "changed": false,
                    "user": cur_dto,
                    "commit_seq": cseq.to_string(),
                }))
            }
        })
    }

    pub fn update_user(
        &mut self,
        user_id: i64,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
        prefs: Option<&Value>,
        update_mask: &[String],
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let select_by_id = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1");
            let existing = conn
                .query_row(&select_by_id, [user_id], |r| {
                    Ok((
                        r.get::<_, Option<String>>("display_name")?,
                        r.get::<_, Option<String>>("avatar_url")?,
                        r.get::<_, Option<String>>("prefs")?,
                        user_dto(r)?,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            let Some((cur_dn, cur_av, cur_prefs_raw, cur_dto)) = existing else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };

            let mut next_dn = cur_dn.clone();
            let mut next_av = cur_av.clone();
            let cur_prefs_val: Value = cur_prefs_raw
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let mut next_prefs_raw = cur_prefs_raw.clone();
            let mut changed = false;

            for field in update_mask {
                match field.as_str() {
                    "display_name" => {
                        let req = display_name.map(|s| s.to_string());
                        if req != cur_dn {
                            next_dn = req;
                            changed = true;
                        }
                    }
                    "avatar_url" => {
                        let req = avatar_url.map(|s| s.to_string());
                        if req != cur_av {
                            next_av = req;
                            changed = true;
                        }
                    }
                    "prefs" => {
                        let req_val = prefs.cloned().unwrap_or(Value::Null);
                        if req_val != cur_prefs_val {
                            next_prefs_raw = if req_val.is_null() {
                                None
                            } else {
                                Some(serde_json::to_string(&req_val).unwrap_or_else(|_| "{}".into()))
                            };
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }

            if changed {
                conn.execute(
                    "UPDATE users SET display_name = ?1, avatar_url = ?2, prefs = ?3, updated_at = ?4 WHERE id = ?5",
                    params![next_dn, next_av, next_prefs_raw, ts, user_id],
                )
                .map_err(StoreError::from)?;
                let commit_seq = Self::advance_commit_seq(conn, now)?;
                let fresh = conn
                    .query_row(&select_by_id, [user_id], user_dto)
                    .map_err(StoreError::from)?;
                Ok(json!({
                    "found": true,
                    "changed": true,
                    "user": fresh,
                    "commit_seq": commit_seq.to_string(),
                }))
            } else {
                let cseq = Self::current_commit_seq(conn)?;
                Ok(json!({
                    "found": true,
                    "changed": false,
                    "user": cur_dto,
                    "commit_seq": cseq.to_string(),
                }))
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_refresh_session(
        &mut self,
        user_id: i64,
        token_hash: &str,
        family_id: &str,
        parent_id: Option<i64>,
        created_at: DateTime<Utc>,
        absolute_expires_at: DateTime<Utc>,
        idle_expires_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let created_ts = format_sqlite_naive_utc(created_at);
        let abs_ts = format_sqlite_naive_utc(absolute_expires_at);
        let idle_ts = format_sqlite_naive_utc(idle_expires_at);

        self.with_write_tx(|conn| {
            let existing = conn
                .query_row(
                    "SELECT id, user_id, family_id, parent_id, created_at, absolute_expires_at, idle_expires_at \
                     FROM refresh_sessions WHERE token_hash = ?1 LIMIT 1",
                    [token_hash],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((sid, ex_uid, ex_fam, ex_par, ex_cr, ex_abs, ex_idle)) = existing {
                let exact = ex_uid == user_id
                    && ex_fam == family_id
                    && ex_par == parent_id
                    && parse_sqlite_utc(&ex_cr) == Some(created_at)
                    && parse_sqlite_utc(&ex_abs) == Some(absolute_expires_at)
                    && parse_sqlite_utc(&ex_idle) == Some(idle_expires_at);
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": exact,
                    "session_id": sid,
                    "family_id": ex_fam,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let user_exists: Option<i64> = conn
                .query_row("SELECT id FROM users WHERE id = ?1 LIMIT 1", [user_id], |r| r.get(0))
                .optional()
                .map_err(StoreError::from)?;
            if user_exists.is_none() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "not_found": "user", "commit_seq": cseq.to_string() }));
            }

            let sid: i64 = conn
                .query_row(
                    "INSERT INTO refresh_sessions \
                     (token_hash, user_id, family_id, parent_id, created_at, absolute_expires_at, idle_expires_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                    params![token_hash, user_id, family_id, parent_id, created_ts, abs_ts, idle_ts],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "session_id": sid,
                "family_id": family_id,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn rotate_refresh_session(
        &mut self,
        token_hash: &str,
        next_token_hash: &str,
        now: DateTime<Utc>,
        idle_expires_at: DateTime<Utc>,
        reuse_grace_seconds: i64,
    ) -> Result<Value, StoreError> {
        let now_ts = format_sqlite_naive_utc(now);
        let idle_ts = format_sqlite_naive_utc(idle_expires_at);
        self.with_write_tx(|conn| {
            let parent = conn
                .query_row(
                    "SELECT id, user_id, family_id, absolute_expires_at, idle_expires_at, used_at, revoked_at \
                     FROM refresh_sessions WHERE token_hash = ?1 LIMIT 1",
                    [token_hash],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((p_id, p_uid, p_fam, p_abs_s, p_idle_s, p_used_s, p_revoked_s)) = parent else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
            };
            if p_revoked_s.is_some() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
            }
            let p_abs = parse_sqlite_utc(&p_abs_s);
            let p_idle = parse_sqlite_utc(&p_idle_s);
            if p_abs.map(|dt| now > dt).unwrap_or(true) || p_idle.map(|dt| now > dt).unwrap_or(true) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
            }

            let user_sql = format!("SELECT {USER_SELECT_COLS} FROM users WHERE id = ?1 LIMIT 1");
            let user_row = conn
                .query_row(&user_sql, [p_uid], |r| {
                    Ok((r.get::<_, Option<i64>>("is_active")?.unwrap_or(0) != 0, user_dto(r)?))
                })
                .optional()
                .map_err(StoreError::from)?;
            let Some((is_active, u_dto)) = user_row else {
                let count = conn
                    .execute(
                        "UPDATE refresh_sessions SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                        params![now_ts, p_fam],
                    )
                    .map_err(StoreError::from)?;
                let cseq = if count > 0 {
                    Self::advance_commit_seq(conn, now)?
                } else {
                    Self::current_commit_seq(conn)?
                };
                return Ok(json!({
                    "status": if count > 0 { "family_revoked" } else { "invalid" },
                    "revoked_count": count as i64,
                    "commit_seq": cseq.to_string(),
                }));
            };
            if !is_active {
                let count = conn
                    .execute(
                        "UPDATE refresh_sessions SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                        params![now_ts, p_fam],
                    )
                    .map_err(StoreError::from)?;
                let cseq = if count > 0 {
                    Self::advance_commit_seq(conn, now)?
                } else {
                    Self::current_commit_seq(conn)?
                };
                return Ok(json!({
                    "status": if count > 0 { "family_revoked" } else { "invalid" },
                    "revoked_count": count as i64,
                    "commit_seq": cseq.to_string(),
                }));
            }

            if let Some(used_s) = p_used_s {
                let elapsed_s = parse_sqlite_utc(&used_s)
                    .map(|dt| (now - dt).num_microseconds().unwrap_or(i64::MAX) as f64 / 1_000_000.0)
                    .unwrap_or(f64::INFINITY);
                if elapsed_s > reuse_grace_seconds as f64 {
                    let count = conn
                        .execute(
                            "UPDATE refresh_sessions SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                            params![now_ts, p_fam],
                        )
                        .map_err(StoreError::from)?;
                    let cseq = if count > 0 {
                        Self::advance_commit_seq(conn, now)?
                    } else {
                        Self::current_commit_seq(conn)?
                    };
                    return Ok(json!({
                        "status": "family_revoked",
                        "revoked_count": count as i64,
                        "commit_seq": cseq.to_string(),
                    }));
                }

                let child = conn
                    .query_row(
                        "SELECT id, token_hash, used_at FROM refresh_sessions \
                         WHERE parent_id = ?1 AND revoked_at IS NULL LIMIT 1",
                        [p_id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;

                let Some((mut cur_id, mut cur_hash, mut cur_used)) = child else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
                };
                if !ct_eq(&cur_hash, next_token_hash) {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
                }
                if cur_used.is_none() {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "status": "exact_replay",
                        "session_id": cur_id,
                        "user_id": p_uid,
                        "family_id": p_fam,
                        "user": u_dto,
                        "commit_seq": cseq.to_string(),
                    }));
                }

                while let Some(u_s) = cur_used {
                    let c_elapsed = parse_sqlite_utc(&u_s)
                        .map(|dt| (now - dt).num_microseconds().unwrap_or(i64::MAX) as f64 / 1_000_000.0)
                        .unwrap_or(f64::INFINITY);
                    if c_elapsed > reuse_grace_seconds as f64 {
                        let count = conn
                            .execute(
                                "UPDATE refresh_sessions SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                                params![now_ts, p_fam],
                            )
                            .map_err(StoreError::from)?;
                        let cseq = if count > 0 {
                            Self::advance_commit_seq(conn, now)?
                        } else {
                            Self::current_commit_seq(conn)?
                        };
                        return Ok(json!({
                            "status": "family_revoked",
                            "revoked_count": count as i64,
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                    let desc = conn
                        .query_row(
                            "SELECT id, token_hash, used_at FROM refresh_sessions \
                             WHERE parent_id = ?1 AND revoked_at IS NULL LIMIT 1",
                            [cur_id],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    let Some((d_id, d_hash, d_used)) = desc else {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({ "status": "invalid", "commit_seq": cseq.to_string() }));
                    };
                    cur_id = d_id;
                    cur_hash = d_hash;
                    cur_used = d_used;
                }

                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "status": "stale_replay",
                    "session_id": cur_id,
                    "user_id": p_uid,
                    "family_id": p_fam,
                    "current_token_hash": cur_hash,
                    "user": u_dto,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let coll: Option<i64> = conn
                .query_row(
                    "SELECT id FROM refresh_sessions WHERE token_hash = ?1 LIMIT 1",
                    [next_token_hash],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if coll.is_some() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "conflict": "next_token_hash", "commit_seq": cseq.to_string() }));
            }

            conn.execute(
                "UPDATE refresh_sessions SET used_at = ?1 WHERE id = ?2",
                params![now_ts, p_id],
            )
            .map_err(StoreError::from)?;
            let child_id: i64 = conn
                .query_row(
                    "INSERT INTO refresh_sessions \
                     (token_hash, user_id, family_id, parent_id, created_at, absolute_expires_at, idle_expires_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                    params![next_token_hash, p_uid, p_fam, p_id, now_ts, p_abs_s, idle_ts],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "status": "rotated",
                "session_id": child_id,
                "user_id": p_uid,
                "family_id": p_fam,
                "user": u_dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn revoke_refresh_family(
        &mut self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let now_ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let fam: Option<String> = conn
                .query_row(
                    "SELECT family_id FROM refresh_sessions WHERE token_hash = ?1 LIMIT 1",
                    [token_hash],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some(family_id) = fam else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "revoked_count": 0,
                    "commit_seq": cseq.to_string(),
                }));
            };
            let count = conn
                .execute(
                    "UPDATE refresh_sessions SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                    params![now_ts, family_id],
                )
                .map_err(StoreError::from)?;
            let cseq = if count > 0 {
                Self::advance_commit_seq(conn, now)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({
                "found": true,
                "changed": count > 0,
                "revoked_count": count as i64,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn create_device(
        &mut self,
        owner_id: i64,
        token_id: &str,
        device_id: &str,
        token_hash: &str,
    ) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let existing = conn
                .query_row(
                    "SELECT id, owner_id, device_id, token_hash, created_at \
                     FROM device_tokens WHERE id = ?1 LIMIT 1",
                    [token_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_id, ex_owner, ex_dev, ex_hash, ex_created)) = existing {
                let exact = ex_owner == owner_id
                    && ex_dev == device_id
                    && ct_eq(&ex_hash, token_hash);
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": exact,
                    "limit_exceeded": false,
                    "token_id": ex_id,
                    "device_id": ex_dev,
                    "created_at": encode_sqlite_datetime(ex_created.as_deref()),
                    "commit_seq": cseq.to_string(),
                }));
            }

            let active_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL",
                    [owner_id],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            if active_cnt >= DEVICE_TOKEN_LIMIT_PER_OWNER {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": false,
                    "limit_exceeded": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let total_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM device_tokens WHERE owner_id = ?1",
                    [owner_id],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let rows_to_prune = (total_cnt - DEVICE_TOKEN_LIMIT_PER_OWNER + 1).max(0);
            if rows_to_prune > 0 {
                let mut stmt = conn
                    .prepare(
                        "SELECT id FROM device_tokens \
                         WHERE owner_id = ?1 AND revoked_at IS NOT NULL \
                         ORDER BY created_at ASC, id ASC LIMIT ?2",
                    )
                    .map_err(StoreError::from)?;
                let revoked_ids: Vec<String> = stmt
                    .query_map(params![owner_id, rows_to_prune], |r| r.get(0))
                    .map_err(StoreError::from)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(StoreError::from)?;
                if revoked_ids.len() as i64 != rows_to_prune {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "created": false,
                        "exact_replay": false,
                        "limit_exceeded": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                for rid in &revoked_ids {
                    conn.execute("DELETE FROM device_tokens WHERE id = ?1", [rid])
                        .map_err(StoreError::from)?;
                }
            }

            conn.execute(
                "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![token_id, owner_id, device_id, token_hash, ts],
            )
            .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "limit_exceeded": false,
                "token_id": token_id,
                "device_id": device_id,
                "created_at": format_python_utc_iso(now),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn revoke_device(&mut self, owner_id: i64, token_id: &str) -> Result<Value, StoreError> {
        let now = Utc::now();
        let ts = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let existing = conn
                .query_row(
                    "SELECT id, revoked_at FROM device_tokens WHERE id = ?1 AND owner_id = ?2 LIMIT 1",
                    params![token_id, owner_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((id, revoked_at)) = existing else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };
            if revoked_at.is_some() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": true,
                    "changed": false,
                    "token_id": id,
                    "revoked_at": encode_sqlite_datetime(revoked_at.as_deref()),
                    "commit_seq": cseq.to_string(),
                }));
            }

            conn.execute(
                "UPDATE device_tokens SET revoked_at = ?1 WHERE id = ?2 AND owner_id = ?3",
                params![ts, token_id, owner_id],
            )
            .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, now)?;
            Ok(json!({
                "found": true,
                "changed": true,
                "token_id": id,
                "revoked_at": format_python_utc_iso(now),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_notification_presence(
        &mut self,
        owner_id: i64,
        client_id: &str,
        client_type: &str,
        visible: bool,
        route: Option<&str>,
        session_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let existing = conn
                .query_row(
                    "SELECT client_id, client_type, visible, route, session_id, last_seen_at \
                     FROM notification_client_presence WHERE owner_id = ?1 AND client_id = ?2 LIMIT 1",
                    params![owner_id, client_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)? != 0,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_cid, ex_ctype, ex_vis, ex_route, ex_sid, ex_seen)) = &existing {
                let durable_dt = ex_seen
                    .as_deref()
                    .and_then(parse_sqlite_utc)
                    .unwrap_or(observed_at);
                let same_payload = ex_ctype == client_type
                    && *ex_vis == visible
                    && ex_route.as_deref() == route
                    && ex_sid.as_deref() == session_id;
                if observed_at == durable_dt && !same_payload {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "idempotency_conflict": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                if observed_at <= durable_dt {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "idempotency_conflict": false,
                        "stale": observed_at < durable_dt,
                        "presence": {
                            "client_id": ex_cid,
                            "client_type": ex_ctype,
                            "visible": ex_vis,
                            "route": ex_route,
                            "session_id": ex_sid,
                            "last_seen_at": format_python_utc_iso(durable_dt),
                        },
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            if existing.is_none() {
                conn.execute(
                    "INSERT INTO notification_client_presence \
                     (owner_id, client_id, client_type, visible, route, session_id, last_seen_at, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7)",
                    params![owner_id, client_id, client_type, i64::from(visible), route, session_id, obs_ts],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE notification_client_presence \
                     SET client_type = ?1, visible = ?2, route = ?3, session_id = ?4, \
                         last_seen_at = ?5, updated_at = ?5 \
                     WHERE owner_id = ?6 AND client_id = ?7",
                    params![client_type, i64::from(visible), route, session_id, obs_ts, owner_id, client_id],
                )
                .map_err(StoreError::from)?;
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "idempotency_conflict": false,
                "stale": false,
                "presence": {
                    "client_id": client_id,
                    "client_type": client_type,
                    "visible": visible,
                    "route": route,
                    "session_id": session_id,
                    "last_seen_at": format_python_utc_iso(observed_at),
                },
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_machine_presence(
        &mut self,
        owner_id: i64,
        device_id: &str,
        state: &str,
        source: &str,
        idle_seconds: Option<i64>,
        measured_at: DateTime<Utc>,
        received_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let meas_ts = format_sqlite_naive_utc(measured_at);
        let recv_ts = format_sqlite_naive_utc(received_at);
        self.with_write_tx(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT id FROM machine_presence WHERE owner_id = ?1 AND device_id = ?2 LIMIT 1",
                    params![owner_id, device_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;

            if exists.is_none() {
                conn.execute(
                    "INSERT INTO machine_presence \
                     (owner_id, device_id, state, source, idle_seconds, measured_at, received_at, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7)",
                    params![owner_id, device_id, state, source, idle_seconds, meas_ts, recv_ts],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE machine_presence \
                     SET state = ?1, source = ?2, idle_seconds = ?3, measured_at = ?4, \
                         received_at = ?5, updated_at = ?5 \
                     WHERE owner_id = ?6 AND device_id = ?7",
                    params![state, source, idle_seconds, meas_ts, recv_ts, owner_id, device_id],
                )
                .map_err(StoreError::from)?;
            }

            let commit_seq = Self::advance_commit_seq(conn, received_at)?;
            Ok(json!({
                "presence": {
                    "owner_id": owner_id,
                    "device_id": device_id,
                    "state": state,
                    "source": source,
                    "idle_seconds": idle_seconds,
                    "measured_at": format_python_utc_iso(measured_at),
                    "received_at": format_python_utc_iso(received_at),
                },
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn record_machine_sleeps(
        &mut self,
        owner_id: i64,
        device_id: &str,
        sleeps: &[(DateTime<Utc>, DateTime<Utc>)],
        received_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let recv_ts = format_sqlite_naive_utc(received_at);
        self.with_write_tx(|conn| {
            let mut recorded: i64 = 0;
            for (slept_at, woke_at) in sleeps {
                let s_ts = format_sqlite_naive_utc(*slept_at);
                let w_ts = format_sqlite_naive_utc(*woke_at);
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM machine_sleeps \
                         WHERE owner_id = ?1 AND device_id = ?2 AND slept_at = ?3 LIMIT 1",
                        params![owner_id, device_id, s_ts],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if exists.is_none() {
                    conn.execute(
                        "INSERT INTO machine_sleeps (owner_id, device_id, slept_at, woke_at, received_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![owner_id, device_id, s_ts, w_ts, recv_ts],
                    )
                    .map_err(StoreError::from)?;
                    recorded += 1;
                } else {
                    conn.execute(
                        "UPDATE machine_sleeps SET woke_at = ?1, received_at = ?2 \
                         WHERE owner_id = ?3 AND device_id = ?4 AND slept_at = ?5",
                        params![w_ts, recv_ts, owner_id, device_id, s_ts],
                    )
                    .map_err(StoreError::from)?;
                }
            }
            let commit_seq = Self::advance_commit_seq(conn, received_at)?;
            Ok(json!({
                "recorded": recorded,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_apns_device(
        &mut self,
        registration_id: &str,
        owner_id: i64,
        platform: &str,
        device_token: &str,
        push_environment: &str,
        app_build_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT id FROM apns_device_registrations WHERE owner_id = ?1 AND device_token = ?2 LIMIT 1",
                    params![owner_id, device_token],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let stored_id = existing.clone().unwrap_or_else(|| registration_id.to_string());
            if existing.is_none() {
                conn.execute(
                    "INSERT INTO apns_device_registrations \
                     (id, owner_id, platform, device_token, push_environment, app_build_id, created_at, updated_at, last_seen_at, revoked_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7, NULL)",
                    params![stored_id, owner_id, platform, device_token, push_environment, app_build_id, obs_ts],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE apns_device_registrations \
                     SET platform = ?1, push_environment = ?2, app_build_id = ?3, \
                         last_seen_at = ?4, updated_at = ?4, revoked_at = NULL \
                     WHERE id = ?5",
                    params![platform, push_environment, app_build_id, obs_ts, stored_id],
                )
                .map_err(StoreError::from)?;
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "registration": {
                    "id": stored_id,
                    "platform": platform,
                    "push_environment": push_environment,
                    "app_build_id": app_build_id,
                    "last_seen_at": format_python_utc_iso(observed_at),
                },
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_apns_live_activity(
        &mut self,
        registration_id: &str,
        owner_id: i64,
        session_id: &str,
        activity_id: &str,
        push_token: &str,
        push_environment: &str,
        app_build_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let mut existing: Option<String> = conn
                .query_row(
                    "SELECT id FROM apns_live_activity_registrations WHERE owner_id = ?1 AND activity_id = ?2 LIMIT 1",
                    params![owner_id, activity_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if existing.is_none() {
                existing = conn
                    .query_row(
                        "SELECT id FROM apns_live_activity_registrations WHERE owner_id = ?1 AND push_token = ?2 LIMIT 1",
                        params![owner_id, push_token],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
            }
            let stored_id = existing.clone().unwrap_or_else(|| registration_id.to_string());
            if existing.is_none() {
                conn.execute(
                    "INSERT INTO apns_live_activity_registrations \
                     (id, owner_id, session_id, activity_id, push_token, push_environment, app_build_id, created_at, updated_at, last_seen_at, ended_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8, NULL)",
                    params![stored_id, owner_id, session_id, activity_id, push_token, push_environment, app_build_id, obs_ts],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE apns_live_activity_registrations \
                     SET session_id = ?1, activity_id = ?2, push_token = ?3, \
                         push_environment = ?4, app_build_id = ?5, last_seen_at = ?6, \
                         updated_at = ?6, ended_at = NULL \
                     WHERE id = ?7",
                    params![session_id, activity_id, push_token, push_environment, app_build_id, obs_ts, stored_id],
                )
                .map_err(StoreError::from)?;
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "registration": {
                    "id": stored_id,
                    "session_id": session_id,
                    "activity_id": activity_id,
                    "push_environment": push_environment,
                    "app_build_id": app_build_id,
                    "last_seen_at": format_python_utc_iso(observed_at),
                },
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn end_apns_live_activity(
        &mut self,
        owner_id: i64,
        activity_id: &str,
        ended_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let ts = format_sqlite_naive_utc(ended_at);
        self.with_write_tx(|conn| {
            let count = conn
                .execute(
                    "UPDATE apns_live_activity_registrations \
                     SET ended_at = ?1, updated_at = ?1 \
                     WHERE owner_id = ?2 AND activity_id = ?3 AND ended_at IS NULL",
                    params![ts, owner_id, activity_id],
                )
                .map_err(StoreError::from)?;
            let cseq = if count > 0 {
                Self::advance_commit_seq(conn, ended_at)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({
                "found": count > 0,
                "commit_seq": cseq.to_string(),
            }))
        })
    }
}
