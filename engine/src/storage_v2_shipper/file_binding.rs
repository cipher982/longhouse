use super::*;

const ANTIGRAVITY_CLAIM_WINDOW: Duration = Duration::from_secs(5);

pub(super) enum FileBinding {
    Resolved {
        session: Option<String>,
        thread: Option<String>,
    },
    Pending(Duration),
}

/// Decide who owns a new range. A previously frozen request already owns its
/// range and must remain deliverable even if its launcher or file disappears.
pub(super) fn resolve_binding(
    conn: &mut Connection,
    canonical_path: &Path,
    path: &Path,
    provider: &str,
    opaque_source_id: &str,
    session_id_override: Option<&str>,
) -> Result<FileBinding> {
    let path_text = canonical_path.to_string_lossy();
    let mut durable_session_id = session_id_override.map(str::to_string);
    if provider.eq_ignore_ascii_case("pi") {
        let claims = crate::turn_claims::default_registry()?.list_all_shared()?;
        match crate::pi_session::bind_discovered_source(conn, canonical_path, &claims)? {
            crate::pi_session::SourceOwnership::Managed(session_id) => {
                if durable_session_id
                    .as_deref()
                    .is_some_and(|override_id| override_id != session_id)
                {
                    anyhow::bail!(
                        "Pi source ownership conflicts with the managed session override"
                    );
                }
                durable_session_id = Some(session_id);
            }
            crate::pi_session::SourceOwnership::Pending if durable_session_id.is_none() => {
                return Ok(FileBinding::Pending(CLAIM_RETRY));
            }
            crate::pi_session::SourceOwnership::Pending
            | crate::pi_session::SourceOwnership::Unclaimed => {
                if let Some(session_id) = durable_session_id.as_deref() {
                    let Ok(provider_thread_id) =
                        crate::pi_session::read_session_header_id(canonical_path)
                    else {
                        return Ok(FileBinding::Pending(CLAIM_RETRY));
                    };
                    crate::pi_session::bind_source_for_thread(
                        conn,
                        canonical_path,
                        session_id,
                        &provider_thread_id,
                    )?;
                }
            }
        }
    }
    if provider.eq_ignore_ascii_case("omp") {
        match crate::omp_session::bind_discovered_source(conn, canonical_path)? {
            crate::omp_session::SourceOwnership::Managed(session_id) => {
                if durable_session_id
                    .as_deref()
                    .is_some_and(|override_id| override_id != session_id)
                {
                    anyhow::bail!(
                        "OMP source ownership conflicts with the managed session override"
                    );
                }
                durable_session_id = Some(session_id);
            }
            crate::omp_session::SourceOwnership::Pending => {
                // A managed wake's session override is not native identity
                // confirmation. Keep the source held until its provider header
                // has been verified against the exact reported binding.
                return Ok(FileBinding::Pending(CLAIM_RETRY));
            }
            crate::omp_session::SourceOwnership::Unclaimed => {
                if let Some(session_id) = durable_session_id.as_deref() {
                    let Ok(native_id) = crate::omp_session::read_session_header(canonical_path)
                    else {
                        return Ok(FileBinding::Pending(CLAIM_RETRY));
                    };
                    crate::omp_session::bind_source_for_thread(
                        conn,
                        canonical_path,
                        session_id,
                        &native_id.native_id,
                    )?;
                }
            }
        }
    }
    // The thread distinguishes a deliberate fork binding from an inherited one.
    let binding = crate::state::session_binding::SessionBinding::new(conn)
        .get_with_thread_for_provider(&path_text, provider)?;
    let binding_thread = binding.as_ref().and_then(|(_, thread)| thread.clone());
    if durable_session_id.is_none() {
        durable_session_id = binding.map(|(session_id, _)| session_id);
    }
    // A worker inherits its parent's environment. Keep its transcript on its
    // own session so the worker flag cannot hide the parent.
    let antigravity_child = if provider.eq_ignore_ascii_case("antigravity") {
        crate::antigravity_subagents::child_of(canonical_path)
    } else {
        None
    };
    if let Some(own_session_id) = antigravity_child
        .as_ref()
        .and_then(|_| crate::pipeline::parser::antigravity_session_id_from_path(canonical_path))
    {
        if let Some(inherited) = durable_session_id
            .as_deref()
            .filter(|session_id| *session_id != own_session_id)
        {
            tracing::warn!(
                path = %canonical_path.display(),
                inherited_session_id = inherited,
                own_session_id = %own_session_id,
                "Antigravity worker transcript carried its parent's session id; shipping it as its own session"
            );
            // A binding that names the parent is the inherited claim itself;
            // drop it so the path stops reading as the parent's transcript.
            let bindings = crate::state::session_binding::SessionBinding::new(conn);
            if bindings
                .get_for_provider(&path_text, provider)?
                .is_some_and(|bound| bound != own_session_id)
            {
                bindings.unbind(&path_text)?;
            }
            durable_session_id = Some(own_session_id);
        }
    }
    if durable_session_id.is_none() {
        if let Some(conversation_uuid) = cursor_agent_transcript_conversation_id(provider, path) {
            let source_was_seen =
                source_epoch::active_source_incarnation(conn, "cursor", opaque_source_id)?
                    .is_some();
            let source_is_fresh = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age <= Duration::from_secs(5));
            let launch_reservation_may_be_pending =
                crate::cursor_launch_binding::launch_reservation_may_be_pending()?;
            match crate::cursor_launch_binding::launch_binding_state_for_conversation(
                &conversation_uuid,
            )? {
                crate::cursor_launch_binding::CursorLaunchBindingState::Managed(binding) => {
                    durable_session_id = Some(binding.session_id);
                }
                crate::cursor_launch_binding::CursorLaunchBindingState::Pending => {
                    return Ok(FileBinding::Pending(CLAIM_RETRY));
                }
                crate::cursor_launch_binding::CursorLaunchBindingState::Unclaimed
                    if should_wait_for_unclaimed_cursor_source(
                        source_was_seen,
                        launch_reservation_may_be_pending,
                        source_is_fresh
                            && crate::cursor_launch_binding::reset_binding_may_be_pending(
                                &conversation_uuid,
                            )?,
                    ) =>
                {
                    // Cursor writes the agent-transcript projection before its
                    // launch probe or completion wake can persist the managed
                    // owner. Hold only that bounded claim window so the first
                    // envelope cannot freeze a duplicate Shadow identity.
                    // The claim lands in a file this source's watcher never
                    // sees, so the caller must come back on its own: a quiet
                    // transcript otherwise waits for the reconciliation scan.
                    return Ok(FileBinding::Pending(CLAIM_RETRY));
                }
                crate::cursor_launch_binding::CursorLaunchBindingState::Unclaimed => {}
            }
        }
    }
    // Only roots can race a launch hook. A worker never claims that launch.
    let antigravity_unclaimed_root = provider.eq_ignore_ascii_case("antigravity")
        && durable_session_id.is_none()
        && antigravity_child.is_none();
    if antigravity_unclaimed_root {
        match crate::antigravity_acp::bind_discovered_source(
            conn,
            canonical_path,
            &crate::turn_claims::default_registry()?.list_all_shared()?,
            &crate::config::get_agent_dir()?,
        )? {
            crate::antigravity_acp::SourceOwnership::Managed(session_id) => {
                durable_session_id = Some(session_id);
            }
            crate::antigravity_acp::SourceOwnership::Pending => {
                return Ok(FileBinding::Pending(CLAIM_RETRY))
            }
            crate::antigravity_acp::SourceOwnership::Unclaimed => {}
        }
    }
    if antigravity_unclaimed_root && durable_session_id.is_none() {
        // Once the first envelope ships the identity is settled. Holding every
        // fresh write would starve a continuously active transcript.
        let never_shipped =
            source_epoch::active_source_epoch(conn, provider, opaque_source_id)?.is_none();
        let remaining = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .and_then(|age| ANTIGRAVITY_CLAIM_WINDOW.checked_sub(age));
        if let (true, Some(remaining)) = (never_shipped, remaining) {
            return Ok(FileBinding::Pending(remaining + Duration::from_millis(250)));
        }
    }
    Ok(FileBinding::Resolved {
        session: durable_session_id,
        thread: binding_thread,
    })
}
