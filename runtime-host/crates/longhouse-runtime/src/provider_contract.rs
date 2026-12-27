use serde_json::Value;

/// The generated provider contract (schemas/managed_providers.yml).
const PROVIDER_CONTRACTS_JSON: &str =
    include_str!("../../../../server/zerg/config/managed_provider_contracts.json");

pub(crate) fn managed_providers() -> &'static [Value] {
    static CONTRACT: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let contract = CONTRACT.get_or_init(|| {
        serde_json::from_str(PROVIDER_CONTRACTS_JSON).expect("generated provider contract")
    });
    contract["providers"]
        .as_array()
        .expect("provider declarations")
}

pub(crate) fn provider_supports_coordination_tools(provider: &str) -> bool {
    managed_providers().iter().any(|row| {
        row["provider"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(provider.trim()))
            && row["coordination_tools"].as_bool() == Some(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordination_requires_an_explicit_provider_capability() {
        for row in managed_providers() {
            let name = row["provider"].as_str().unwrap();
            assert_eq!(
                Some(provider_supports_coordination_tools(name)),
                row["coordination_tools"].as_bool(),
                "{name} must declare coordination support"
            );
        }
        assert!(provider_supports_coordination_tools(" Codex "));
        assert!(!provider_supports_coordination_tools("antigravity"));
        assert!(!provider_supports_coordination_tools("unknown"));
    }
}
