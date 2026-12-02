//! Secret template resolution for integration configs.
//!
//! Scans `BTreeMap<String, String>` values for `{secret:KEY}` patterns
//! and substitutes them with values from the [`SecretsVault`].
//! [`resolve_secret_templates`] leaves a template whose secret is not set
//! as it is; [`fill_secret_templates`] names each such secret instead.

use std::collections::{BTreeMap, BTreeSet};

use super::vault::SecretsVault;

/// Fill `config`'s `{secret:KEY}` templates for `tenant`, or name each
/// secret they name that is not set: none is set without a vault.
///
/// A value a secret holds is put in as it is, never read for templates.
///
/// # Errors
///
/// The names of the secrets that are not set, each once.
pub fn fill_secret_templates(
    config: &BTreeMap<String, String>,
    vault: Option<&SecretsVault>,
    tenant: &str,
) -> Result<BTreeMap<String, String>, BTreeSet<String>> {
    let mut unset = BTreeSet::new();
    let filled = config
        .iter()
        .map(|(k, v)| (k.clone(), fill_value(v, vault, tenant, &mut unset)))
        .collect();
    if unset.is_empty() {
        Ok(filled)
    } else {
        Err(unset)
    }
}

/// Resolve `{secret:KEY}` patterns in integration config values.
///
/// For each value in `config`, every occurrence of `{secret:KEY}` is
/// replaced with the corresponding secret from `vault` for the given
/// `tenant`. If a secret is not found, the pattern is left verbatim.
///
/// Multiple templates in a single value are supported.
pub fn resolve_secret_templates(
    config: &BTreeMap<String, String>,
    vault: &SecretsVault,
    tenant: &str,
) -> BTreeMap<String, String> {
    config
        .iter()
        .map(|(k, v)| {
            let value = fill_value(v, Some(vault), tenant, &mut BTreeSet::new());
            (k.clone(), value)
        })
        .collect()
}

/// Template prefix for secret references.
const SECRET_PREFIX: &str = "{secret:";

/// Resolve all `{secret:...}` patterns within a single string value, adding
/// the name of each secret that is not set to `unset`.
fn fill_value(
    value: &str,
    vault: Option<&SecretsVault>,
    tenant: &str,
    unset: &mut BTreeSet<String>,
) -> String {
    let mut result = String::with_capacity(value.len());
    let mut remaining = value;

    while let Some(start) = remaining.find(SECRET_PREFIX) {
        // Push everything before the pattern.
        result.push_str(&remaining[..start]);

        let after_prefix = &remaining[start + SECRET_PREFIX.len()..];
        if let Some(end) = after_prefix.find('}') {
            let key = &after_prefix[..end];
            if let Some(secret) = vault.and_then(|vault| vault.get_secret(tenant, key)) {
                result.push_str(&secret);
            } else {
                // Missing secret — leave the pattern as-is.
                unset.insert(key.to_string());
                let pattern_end = start + SECRET_PREFIX.len() + end + 1;
                result.push_str(&remaining[start..pattern_end]);
            }
            remaining = &after_prefix[end + 1..];
        } else {
            // No closing brace — treat as literal text.
            result.push_str(&remaining[start..]);
            remaining = "";
        }
    }

    // Push any trailing text after the last pattern.
    result.push_str(remaining);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_vault() -> SecretsVault {
        let vault = SecretsVault::new(&[0x42u8; 32]);
        vault.cache_secret("t1", "API_KEY", "sk-live-abc123".into());
        vault.cache_secret("t1", "DB_PASS", "hunter2".into());
        vault
    }

    #[test]
    fn template_with_valid_secret_resolves() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert("auth".into(), "Bearer {secret:API_KEY}".into());

        let resolved = resolve_secret_templates(&config, &vault, "t1");
        assert_eq!(resolved["auth"], "Bearer sk-live-abc123");
    }

    #[test]
    fn missing_secret_left_as_is() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert("token".into(), "{secret:MISSING_KEY}".into());

        let resolved = resolve_secret_templates(&config, &vault, "t1");
        assert_eq!(resolved["token"], "{secret:MISSING_KEY}");
    }

    #[test]
    fn multiple_templates_in_one_value() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert(
            "dsn".into(),
            "user:{secret:API_KEY}@host/{secret:DB_PASS}".into(),
        );

        let resolved = resolve_secret_templates(&config, &vault, "t1");
        assert_eq!(resolved["dsn"], "user:sk-live-abc123@host/hunter2");
    }

    #[test]
    fn no_templates_passthrough() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert("url".into(), "https://example.com".into());
        config.insert("method".into(), "POST".into());

        let resolved = resolve_secret_templates(&config, &vault, "t1");
        assert_eq!(resolved["url"], "https://example.com");
        assert_eq!(resolved["method"], "POST");
    }

    #[test]
    fn nested_and_malformed_patterns_dont_panic() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        // Unclosed brace
        config.insert("a".into(), "{secret:NO_CLOSE".into());
        // Nested (inner just treated as key chars)
        config.insert("b".into(), "{secret:{secret:API_KEY}}".into());
        // Empty key
        config.insert("c".into(), "{secret:}".into());
        // Just the prefix
        config.insert("d".into(), "{secret:".into());

        let resolved = resolve_secret_templates(&config, &vault, "t1");
        // Unclosed: left as literal
        assert_eq!(resolved["a"], "{secret:NO_CLOSE");
        // Nested: first match is key "{secret:API_KEY", which won't exist
        assert_eq!(resolved["b"], "{secret:{secret:API_KEY}}");
        // Empty key: no secret with empty name → left as-is
        assert_eq!(resolved["c"], "{secret:}");
        // Just prefix, no close: left as literal
        assert_eq!(resolved["d"], "{secret:");
    }

    #[test]
    fn wrong_tenant_does_not_resolve() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert("key".into(), "{secret:API_KEY}".into());

        let resolved = resolve_secret_templates(&config, &vault, "other-tenant");
        assert_eq!(resolved["key"], "{secret:API_KEY}");
    }

    #[test]
    fn fill_names_each_unset_secret_once() {
        let vault = test_vault();
        let mut config = BTreeMap::new();
        config.insert("a".into(), "{secret:B_KEY}{secret:API_KEY}".into());
        config.insert("b".into(), "{secret:A_KEY} {secret:B_KEY}".into());

        let unset = fill_secret_templates(&config, Some(&vault), "t1").unwrap_err();
        assert_eq!(unset.into_iter().collect::<Vec<_>>(), ["A_KEY", "B_KEY"]);

        let unset = fill_secret_templates(&config, None, "t1").unwrap_err();
        assert_eq!(
            unset.into_iter().collect::<Vec<_>>(),
            ["API_KEY", "A_KEY", "B_KEY"]
        );
    }

    #[test]
    fn fill_puts_values_in_as_they_are() {
        let vault = test_vault();
        vault.cache_secret("t1", "TEMPLATE", "{secret:UNSET}".into());
        let mut config = BTreeMap::new();
        config.insert("auth".into(), "Bearer {secret:TEMPLATE}".into());
        config.insert("url".into(), "https://example.com".into());

        let filled = fill_secret_templates(&config, Some(&vault), "t1").unwrap();
        assert_eq!(filled["auth"], "Bearer {secret:UNSET}");
        assert_eq!(filled["url"], "https://example.com");

        config.remove("auth");
        let filled = fill_secret_templates(&config, None, "t1").unwrap();
        assert_eq!(filled["url"], "https://example.com");
    }
}
