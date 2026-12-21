/// One lock for every test that points process-global agent state at its own
/// tree, including `LONGHOUSE_HOME`, `HOME`, `LONGHOUSE_MANAGED_PROVIDER`, the outbox
/// dirs and the claim dir.
///
/// Each module used to keep its own lock, which meant a test in one module could
/// mutate the environment while a test in another read it: the suite passed one
/// test at a time and failed under parallel execution in a different place on
/// every run. No test holds a second lock while holding this one.
#[cfg(test)]
pub fn agent_state_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}
