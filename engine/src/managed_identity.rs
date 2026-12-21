//! A provider inherits settings, never authority over a session. The launcher
//! publishes that separately through ConversationLock after it knows the PID.
//! Raw execve and both Command types use the same scrub list.

use crate::managed_identity_contract::{
    ManagedProvider, NEVER_EXPORTED_KEYS, NEVER_INHERITED_KEYS,
};

/// Somewhere an environment can be written. The launchers spawn through three
/// different mechanisms -- `std::process::Command`, `tokio::process::Command`,
/// and a raw `execve` -- and the overlay has to reach all of them without
/// forcing them into one spawn path.
pub trait EnvSink {
    fn set_var(&mut self, key: &str, value: &str);
    fn unset_var(&mut self, key: &str);
}

impl EnvSink for std::process::Command {
    fn set_var(&mut self, key: &str, value: &str) {
        self.env(key, value);
    }
    fn unset_var(&mut self, key: &str) {
        self.env_remove(key);
    }
}

impl EnvSink for tokio::process::Command {
    fn set_var(&mut self, key: &str, value: &str) {
        self.env(key, value);
    }
    fn unset_var(&mut self, key: &str) {
        self.env_remove(key);
    }
}

pub struct ManagedIdentity(ManagedProvider);

impl ManagedIdentity {
    pub fn new(provider: ManagedProvider) -> Self {
        Self(provider)
    }

    fn allowed(&self, key: &str) -> bool {
        debug_assert!(
            key.starts_with("LONGHOUSE_"),
            "unexpected {} setting: {key}",
            self.0.as_str()
        );
        !NEVER_EXPORTED_KEYS.contains(&key)
    }

    /// Scrub every inheritable identity key without claiming one. An anonymous
    /// worker is meant to carry no session; without this it carries whichever
    /// session happened to spawn it.
    pub fn scrub<S: EnvSink>(sink: &mut S) {
        for key in NEVER_INHERITED_KEYS {
            sink.unset_var(key);
        }
    }

    pub fn apply<S: EnvSink>(&self, sink: &mut S, owned: &[(&str, &str)]) {
        Self::scrub(sink);
        for (key, value) in owned {
            if self.allowed(key) {
                sink.set_var(key, value);
            }
        }
    }

    /// Apply to a raw environment list for `execve`, which cannot go through
    /// `Command`. Returns the scrubbed inherited pairs with the overlay and the
    /// launcher's own keys appended:
    /// a duplicate key in an exec environment resolves to whichever copy comes
    /// first, so the inherited copies must be dropped rather than shadowed.
    pub fn apply_to_pairs(
        &self,
        inherited: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
        owned: &[(&str, Vec<u8>)],
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = inherited
            .filter(|(key, _)| {
                !NEVER_INHERITED_KEYS
                    .iter()
                    .any(|scrubbed| key.as_slice() == scrubbed.as_bytes())
            })
            .collect();
        for (key, value) in owned {
            if !self.allowed(key) {
                continue;
            }
            pairs.push((key.as_bytes().to_vec(), value.clone()));
        }
        pairs
    }
}

#[cfg(test)]
pub fn never_inherited_keys() -> &'static [&'static str] {
    NEVER_INHERITED_KEYS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_identity_contract::ALL_MANAGED_PROVIDERS;

    #[test]
    fn every_parent_child_pair_discards_all_ambient_authority() {
        for parent in ALL_MANAGED_PROVIDERS {
            for child in ALL_MANAGED_PROVIDERS {
                let identity = ManagedIdentity::new(*child);
                let mut command = std::process::Command::new("fixture");
                let mut async_command = tokio::process::Command::new("fixture");
                let mut raw = vec![(b"PATH".to_vec(), b"/bin".to_vec())];
                for key in NEVER_INHERITED_KEYS {
                    command.env(key, parent.as_str());
                    async_command.env(key, parent.as_str());
                    for _ in 0..2 {
                        raw.push((key.as_bytes().to_vec(), parent.as_str().as_bytes().to_vec()));
                    }
                }
                let owned: Vec<_> = NEVER_EXPORTED_KEYS
                    .iter()
                    .map(|key| (*key, "fake"))
                    .collect();
                identity.apply(&mut command, &owned);
                identity.apply(&mut async_command, &owned);
                for cmd in [&command, async_command.as_std()] {
                    assert!(cmd.get_envs().all(|(_, v)| v.is_none()));
                }
                let raw_owned: Vec<_> = owned
                    .iter()
                    .map(|(k, v)| (*k, v.as_bytes().to_vec()))
                    .collect();
                assert_eq!(
                    identity.apply_to_pairs(raw.into_iter(), &raw_owned),
                    [(b"PATH".to_vec(), b"/bin".to_vec())]
                );
            }
        }
    }
}
