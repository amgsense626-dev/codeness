//! Security utilities for credential handling and constant-time operations.

use std::ffi::OsString;
use std::process::Command;
use subtle::ConstantTimeEq;

/// Compares two strings using constant-time comparison to prevent timing attacks.
///
/// # Arguments
/// * `provided` - User-provided credential/token
/// * `expected` - Expected credential/token
///
/// # Returns
/// True if strings match, false otherwise (always takes same time for same-length inputs)
///
/// # Example
/// ```ignore
/// if constant_time_string_eq(&user_state, expected_state) {
///     // State matches, proceed
/// } else {
///     bail!("OAuth callback state did not match");
/// }
/// ```
///
/// # Security Note
/// Equal-length inputs are compared in constant time. Byte lengths are public.
#[must_use]
pub fn constant_time_string_eq(provided: &str, expected: &str) -> bool {
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

/// Compares two byte slices using constant-time comparison.
///
/// Same security guarantees as [`constant_time_string_eq`] but for byte slices.
#[must_use]
pub fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    provided.ct_eq(expected).unwrap_u8() == 1
}

/// Explicit provider, OAuth, cloud, CI, container, and telemetry credential
/// environment variable names scrubbed across subprocess boundaries (hooks,
/// LSP servers, MCP servers, `apiKeyHelper`, and scrubbed shell commands).
///
/// [`is_subprocess_credential_env_name`] pairs this explicit list with
/// name-shape matching (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, etc.) so future
/// providers and custom SDK secrets fail closed; this list covers names whose
/// credential role is not obvious from token shape alone (such as custom
/// headers, cloud credential file paths/profiles, and GitHub Actions'
/// `ALL_INPUTS`).
pub const SUBPROCESS_CREDENTIAL_ENV_VARS: &[&str] = &[
    "CODENESS_API_KEY",
    "CODENESS_BEDROCK_BEARER_TOKEN",
    "CODENESS_VERTEX_ACCESS_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_URL",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "CLOUDSDK_AUTH_ACCESS_TOKEN",
    "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
    "CLOUDSDK_AUTH_LOGIN_CONFIG_FILE",
    "CLOUDSDK_CONFIG",
    "GOOGLE_OAUTH_ACCESS_TOKEN",
    "AZURE_CLIENT_SECRET",
    "AZURE_CLIENT_CERTIFICATE_PATH",
    "AZURE_CLIENT_CERTIFICATE_PASSWORD",
    "AZURE_FEDERATED_TOKEN_FILE",
    "AZURE_USERNAME",
    "AZURE_PASSWORD",
    "AZURE_CONFIG_DIR",
    "IDENTITY_ENDPOINT",
    "IDENTITY_HEADER",
    "MSI_ENDPOINT",
    "MSI_SECRET",
    "AZURE_STORAGE_KEY",
    "AZURE_DEVOPS_EXT_PAT",
    "DOCKER_AUTH_CONFIG",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "ALL_INPUTS",
    "OVERRIDE_GITHUB_TOKEN",
    "DEFAULT_WORKFLOW_TOKEN",
    "SSH_SIGNING_KEY",
];

/// Returns `true` if `name` identifies a provider, OAuth, cloud, CI, or
/// token-like credential environment variable that should be scrubbed before
/// spawning untrusted or least-privilege subprocesses.
///
/// Classification is ASCII case-insensitive (matching Windows environment
/// semantics) and strips a leading `INPUT_` prefix (GitHub Actions' convention
/// for duplicating `with:` inputs) before checking:
/// 1. [`SUBPROCESS_CREDENTIAL_ENV_VARS`] exact known names,
/// 2. single credential words split on non-ASCII-alphanumeric separators,
/// 3. adjacent two-word credential pairs (e.g., `API_KEY`, `CLIENT_SECRET`),
/// 4. compact credential suffixes (`TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`,
///    `CREDENTIAL`).
///
/// Ordinary system, proxy, plugin, and non-secret configuration variables
/// (such as `PATH`, `TEMP`, `HOME`, `USERPROFILE`, `SystemRoot`, `COMSPEC`,
/// `LANG`, `HTTP_PROXY`, `NO_PROXY`, `CLAUDE_PLUGIN_ROOT`, and
/// `CLAUDE_CODE_MAX_OUTPUT_TOKENS`) return `false`.
#[must_use]
pub fn is_subprocess_credential_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let normalized = upper.strip_prefix("INPUT_").unwrap_or(&upper);
    if SUBPROCESS_CREDENTIAL_ENV_VARS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(normalized))
    {
        return true;
    }
    let parts: Vec<&str> = normalized
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.iter().any(|part| {
        matches!(
            *part,
            "TOKEN"
                | "SECRET"
                | "SECRETS"
                | "PASSWORD"
                | "PASSWD"
                | "PASSPHRASE"
                | "APIKEY"
                | "ACCESSKEY"
                | "PRIVATEKEY"
                | "SECRETKEY"
                | "SIGNINGKEY"
                | "ENCRYPTIONKEY"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "AUTHORIZATION"
                | "BEARER"
                | "COOKIE"
                | "COOKIES"
        )
    }) {
        return true;
    }
    parts.windows(2).any(|pair| {
        matches!(
            pair,
            [
                "API" | "ACCESS" | "PRIVATE" | "SIGNING" | "ENCRYPTION",
                "KEY"
            ] | ["CLIENT", "SECRET" | "CERTIFICATE"]
        )
    }) || ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}

/// Like [`is_subprocess_credential_env_name`], but exempts exact variable names
/// listed in `keep` (matched ASCII case-insensitively against the raw `name`).
///
/// Useful for callers with non-secret configuration variables whose names
/// contain credential-shaped words (for example,
/// `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`).
#[must_use]
pub fn is_subprocess_credential_env_name_except(name: &str, keep: &[&str]) -> bool {
    if keep
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
    {
        return false;
    }
    is_subprocess_credential_env_name(name)
}

/// Removes inherited and previously staged credential environment variables
/// from `command`, except any variable names explicitly allowlisted in `keep`
/// (matched ASCII case-insensitively).
///
/// Callers that apply an explicit per-server or per-hook environment overlay
/// (such as MCP `transport.env` or LSP `config.env`) should apply that overlay
/// **after** calling this helper so deliberate grants keep precedence while
/// inherited ambient credentials remain scrubbed.
pub fn scrub_command_credential_env_except(command: &mut Command, keep: &[&str]) {
    let mut to_remove: Vec<OsString> = std::env::vars_os()
        .filter_map(|(name, _)| {
            is_subprocess_credential_env_name_except(&name.to_string_lossy(), keep).then_some(name)
        })
        .collect();
    for (name, value) in command.get_envs() {
        if value.is_some()
            && is_subprocess_credential_env_name_except(&name.to_string_lossy(), keep)
        {
            to_remove.push(name.to_os_string());
        }
    }
    for name in to_remove {
        command.env_remove(name);
    }
}

/// Removes inherited and previously staged credential environment variables
/// from `command` with no allowlist exemptions.
///
/// Equivalent to `scrub_command_credential_env_except(command, &[])`.
pub fn scrub_command_credential_env(command: &mut Command) {
    scrub_command_credential_env_except(command, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_and_byte_equality_compare_exact_utf8() {
        for (left, right, equal) in [
            ("", "", true),
            ("", "x", false),
            ("x", "", false),
            ("abc", "abd", false),
            ("ab", "abc", false),
            ("台北", "台北", true),
            ("台北", "台南", false),
            ("é", "e\u{301}", false),
            ("a\0b", "a\0c", false),
        ] {
            assert_eq!(constant_time_string_eq(left, right), equal);
            assert_eq!(constant_time_eq(left.as_bytes(), right.as_bytes()), equal);
        }
        assert!(constant_time_eq(&[0, 255], &[0, 255]));
        assert!(!constant_time_eq(&[0, 255], &[0, 254]));
    }

    #[test]
    fn explicit_credential_env_list_is_classified_with_and_without_input_prefix() {
        for name in SUBPROCESS_CREDENTIAL_ENV_VARS {
            assert!(
                is_subprocess_credential_env_name(name),
                "expected explicit credential var {name} to be classified as secret"
            );
            let input_prefixed = format!("INPUT_{name}");
            assert!(
                is_subprocess_credential_env_name(&input_prefixed),
                "expected GitHub Actions duplicate {input_prefixed} to be classified as secret"
            );
        }
    }

    #[test]
    fn classifies_provider_oauth_cloud_ci_and_shape_credential_vars() {
        for secret in [
            // Provider API keys and headers
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "CODENESS_API_KEY",
            "CODENESS_BEDROCK_BEARER_TOKEN",
            "CODENESS_VERTEX_ACCESS_TOKEN",
            // OAuth / session / descriptor credentials
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
            "CLAUDE_BRIDGE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_OAUTH_TOKEN_URL",
            // Cloud, CI, container, telemetry credentials
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_SECURITY_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_PROFILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "CLOUDSDK_AUTH_ACCESS_TOKEN",
            "AZURE_CLIENT_SECRET",
            "AZURE_CLIENT_CERTIFICATE_PATH",
            "AZURE_DEVOPS_EXT_PAT",
            "MSI_SECRET",
            "IDENTITY_HEADER",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "DOCKER_AUTH_CONFIG",
            "ALL_INPUTS",
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
            "ACTIONS_RUNTIME_URL",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "SSH_SIGNING_KEY",
            // GitHub Actions INPUT_ duplicates
            "INPUT_ANTHROPIC_API_KEY",
            "INPUT_OPENAI_API_KEY",
            "INPUT_GH_TOKEN",
            "INPUT_SYNTHETIC_API_KEY",
            // Generic name-shape rules (*_TOKEN, *_SECRET, *_API_KEY, *_PASSWORD, *_CREDENTIAL, etc.)
            "SYNTHETIC_CUSTOM_TOKEN",
            "SYNTHETIC_APP_SECRET",
            "SYNTHETIC_APP_SECRETS",
            "SYNTHETIC_PROVIDER_API_KEY",
            "SYNTHETIC_PROVIDER_APIKEY",
            "SYNTHETIC_DB_PASSWORD",
            "SYNTHETIC_DB_PASSWD",
            "SYNTHETIC_KEY_PASSPHRASE",
            "SYNTHETIC_SERVICE_CREDENTIAL",
            "SYNTHETIC_SERVICE_CREDENTIALS",
            "SYNTHETIC_ACCESS_KEY",
            "SYNTHETIC_PRIVATE_KEY",
            "SYNTHETIC_SIGNING_KEY",
            "SYNTHETIC_ENCRYPTION_KEY",
            "SYNTHETIC_CLIENT_SECRET",
            "SYNTHETIC_CLIENT_CERTIFICATE_PATH",
            "SYNTHETIC_AUTHORIZATION_HEADER",
            "SYNTHETIC_BEARER_VALUE",
            "SYNTHETIC_SESSION_COOKIE",
            // Compact suffixes without underscore boundary
            "SYNTHETICTOKEN",
            "SYNTHETICSECRET",
            "SYNTHETICPASSWORD",
            "SYNTHETICPASSWD",
            "SYNTHETICCREDENTIAL",
        ] {
            assert!(
                is_subprocess_credential_env_name(secret),
                "expected {secret} to be classified as a credential env var"
            );
        }
    }

    #[test]
    fn classification_is_case_insensitive_for_windows_env_names() {
        for mixed in [
            "anthropic_api_key",
            "OpenAi_Api_Key",
            "Codeness_Api_Key",
            "gh_token",
            "aws_secret_access_key",
            "docker_auth_config",
            "input_openai_api_key",
            "Input_Gh_Token",
            "synthetic_custom_token",
            "Synthetic_Client_Secret",
            "syntheticpassword",
        ] {
            assert!(
                is_subprocess_credential_env_name(mixed),
                "expected mixed-case {mixed} to be classified as a credential env var"
            );
        }
    }

    #[test]
    fn preserves_safe_system_proxy_plugin_and_non_secret_config_vars() {
        for safe in [
            "PATH",
            "TEMP",
            "TMP",
            "HOME",
            "USERPROFILE",
            "SystemRoot",
            "SYSTEMROOT",
            "COMSPEC",
            "LANG",
            "LC_ALL",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "SSH_AUTH_SOCK",
            "CLAUDE_PLUGIN_ROOT",
            "CLAUDE_PLUGIN_DATA",
            "CLAUDE_PROJECT_DIR",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "CODENESS_SAFE_TEST_MARKER",
            "LSP_DISCOVERY_MARKER",
            "",
            "INPUT_",
        ] {
            assert!(
                !is_subprocess_credential_env_name(safe),
                "expected safe var {safe:?} not to be classified as a credential"
            );
        }
    }

    #[test]
    fn generated_credential_markers_are_case_and_separator_insensitive() {
        let separators = ["_", "-", ".", "::"];
        let credential_words = ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"];
        for separator in separators {
            for word in credential_words {
                let upper = format!("SYNTHETIC{separator}{word}");
                let lower = upper.to_ascii_lowercase();
                let input_upper = format!("INPUT_{upper}");
                let input_lower = input_upper.to_ascii_lowercase();
                for name in [&upper, &lower, &input_upper, &input_lower] {
                    assert!(
                        is_subprocess_credential_env_name(name),
                        "expected generated credential-shaped name {name} to be classified"
                    );
                }
            }
        }

        for safe in [
            "SYNTHETIC_PATH",
            "SYNTHETIC_OUTPUT_MODE",
            "INPUT_HOME",
            "HTTPS_PROXY",
            "CLAUDE_PLUGIN_ROOT",
        ] {
            assert!(
                !is_subprocess_credential_env_name(safe),
                "expected generated non-credential name {safe} to remain allowed"
            );
        }
    }

    #[test]
    fn explicit_child_environment_overlay_regrants_only_the_named_credential() {
        let mut command = Command::new("synthetic-child");
        command
            .env("SYNTHETIC_API_KEY", "inherited-marker")
            .env("SYNTHETIC_SAFE_MARKER", "safe-marker");

        scrub_command_credential_env(&mut command);
        command.env("SYNTHETIC_API_KEY", "explicit-marker");

        let value = |target: &str| {
            command
                .get_envs()
                .find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case(target))
                .and_then(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
        };
        assert_eq!(
            value("SYNTHETIC_API_KEY").as_deref(),
            Some("explicit-marker")
        );
        assert_eq!(
            value("SYNTHETIC_SAFE_MARKER").as_deref(),
            Some("safe-marker")
        );
    }

    #[test]
    fn allowlist_exemptions_match_case_insensitively_without_weakening_other_rules() {
        let keep = &["CLAUDE_CODE_API_KEY_HELPER_TTL_MS"];
        // Without exemption, `API_KEY` triggers classification.
        assert!(is_subprocess_credential_env_name(
            "CLAUDE_CODE_API_KEY_HELPER_TTL_MS"
        ));
        // With exemption, exact and mixed-case matches are kept.
        assert!(!is_subprocess_credential_env_name_except(
            "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
            keep
        ));
        assert!(!is_subprocess_credential_env_name_except(
            "claude_code_api_key_helper_ttl_ms",
            keep
        ));
        // `INPUT_`-prefixed variants are not exempted by the raw allowlist name.
        assert!(is_subprocess_credential_env_name_except(
            "INPUT_CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
            keep
        ));
        // Other credentials remain classified even when an allowlist is active.
        assert!(is_subprocess_credential_env_name_except(
            "OPENAI_API_KEY",
            keep
        ));
        assert!(is_subprocess_credential_env_name_except(
            "SYNTHETIC_CUSTOM_TOKEN",
            keep
        ));
    }

    #[test]
    fn scrub_command_removes_staged_credentials_and_honors_allowlist() {
        let mut cmd = Command::new("synthetic-child");
        cmd.env("OPENAI_API_KEY", "synthetic-openai-value")
            .env("anthropic_api_key", "synthetic-anthropic-value")
            .env("INPUT_GH_TOKEN", "synthetic-gh-value")
            .env("SYNTHETIC_CUSTOM_SECRET", "synthetic-secret-value")
            .env("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "60000")
            .env("CODENESS_SAFE_MARKER", "synthetic-safe-value")
            .env("LANG", "en_US.UTF-8");

        scrub_command_credential_env_except(&mut cmd, &["CLAUDE_CODE_API_KEY_HELPER_TTL_MS"]);

        let lookup = |target: &str| {
            cmd.get_envs()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(target))
                .map(|(_, v)| v.map(|val| val.to_string_lossy().into_owned()))
        };

        assert_eq!(lookup("OPENAI_API_KEY"), Some(None));
        assert_eq!(lookup("anthropic_api_key"), Some(None));
        assert_eq!(lookup("INPUT_GH_TOKEN"), Some(None));
        assert_eq!(lookup("SYNTHETIC_CUSTOM_SECRET"), Some(None));
        assert_eq!(
            lookup("CLAUDE_CODE_API_KEY_HELPER_TTL_MS"),
            Some(Some("60000".to_string()))
        );
        assert_eq!(
            lookup("CODENESS_SAFE_MARKER"),
            Some(Some("synthetic-safe-value".to_string()))
        );
        assert_eq!(lookup("LANG"), Some(Some("en_US.UTF-8".to_string())));

        // Full scrub without exemptions removes the previously exempted key too.
        scrub_command_credential_env(&mut cmd);
        let after_full = cmd
            .get_envs()
            .find(|(k, _)| {
                k.to_string_lossy()
                    .eq_ignore_ascii_case("CLAUDE_CODE_API_KEY_HELPER_TTL_MS")
            })
            .map(|(_, v)| v.map(|val| val.to_string_lossy().into_owned()));
        assert_eq!(after_full, Some(None));
    }
}
