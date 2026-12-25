//! Agent file writes — the `agentFileUtils.ts` half of legacy `/agents`.
//!
//! Legacy's menu (`AgentsMenu`) creates, edits and deletes Markdown agents; this
//! module is the UI-agnostic port of that file layer, so a future TUI menu calls
//! exactly what `codeness agents create|edit|delete` calls here.
//!
//! Write targets: project scope is `cwd/.claude/agents` (legacy
//! `agentFileUtils.ts:77`), user scope is the writable native home
//! (`CLAUDE_CONFIG_DIR`-independent `.codeness` home), not an implicitly adopted
//! configuration tree from a previous brand.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::agents::{AgentDefinition, AgentSource};
use crate::model_tiers::ModelTier;

/// `formatAgentAsMarkdown` (`agentFileUtils.ts:30-65`): field order and
/// ordinary values stay byte-compatible with the legacy writer. Frontmatter
/// scalars are validated before rendering; description line breaks are escaped.
pub fn format_agent_as_markdown(
    agent_type: &str,
    when_to_use: &str,
    tools: Option<&[String]>,
    system_prompt: &str,
    color: Option<&str>,
    model: Option<&str>,
    model_tier: Option<ModelTier>,
    memory: Option<&str>,
    effort: Option<&str>,
) -> Result<String> {
    validate_agent_frontmatter(
        agent_type,
        when_to_use,
        tools,
        color,
        model,
        model_tier,
        memory,
        effort,
    )?;
    let escaped = when_to_use
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    let mut output = format!("---\nname: {agent_type}\ndescription: \"{escaped}\"\n");
    if let Some(tools) = tools {
        if !(tools.len() == 1 && tools[0] == "*") {
            output.push_str(&format!("tools: {}\n", tools.join(", ")));
        }
    }
    if let Some(model) = model.filter(|value| !value.is_empty()) {
        // Keep ordinary IDs byte-compatible with the old writer. A number, YAML
        // keyword or punctuation-led deployment name needs to be a quoted string.
        let plain = model.starts_with(|c: char| c.is_ascii_alphabetic())
            && model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
            && !model.ends_with(':')
            && !matches!(
                model.to_ascii_lowercase().as_str(),
                "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n"
            )
            && model.parse::<f64>().is_err();
        if plain {
            output.push_str(&format!("model: {model}\n"));
        } else {
            output.push_str(&format!("model: {}\n", serde_json::Value::from(model)));
        }
    } else if let Some(tier) = model_tier {
        output.push_str(&format!("modelTier: {}\n", tier.as_str()));
    }
    if let Some(effort) = effort.filter(|value| !value.is_empty()) {
        output.push_str(&format!("effort: {effort}\n"));
    }
    if let Some(color) = color.filter(|value| !value.is_empty()) {
        output.push_str(&format!("color: {color}\n"));
    }
    if let Some(memory) = memory.filter(|value| !value.is_empty()) {
        output.push_str(&format!("memory: {memory}\n"));
    }
    output.push_str("---\n\n");
    output.push_str(system_prompt);
    output.push('\n');
    Ok(output)
}

fn validate_frontmatter_scalar(field: &str, value: &str, multiline: bool) -> Result<()> {
    if let Some(character) = value.chars().find(|character| {
        matches!(character, '\u{2028}' | '\u{2029}')
            || character.is_control() && !(multiline && matches!(character, '\r' | '\n'))
    }) {
        bail!(
            "Agent {field} contains disallowed control character U+{:04X}",
            character as u32
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_agent_frontmatter(
    agent_type: &str,
    when_to_use: &str,
    tools: Option<&[String]>,
    color: Option<&str>,
    model: Option<&str>,
    model_tier: Option<ModelTier>,
    memory: Option<&str>,
    effort: Option<&str>,
) -> Result<()> {
    validate_frontmatter_scalar("name", agent_type, false)?;
    validate_frontmatter_scalar("description", when_to_use, true)?;
    if let Some(tools) = tools {
        for tool in tools {
            validate_frontmatter_scalar("tools", tool, false)?;
        }
    }
    for (field, value) in [
        ("color", color),
        ("model", model),
        ("memory", memory),
        ("effort", effort),
    ]
    .into_iter()
    .filter_map(|(field, value)| value.map(|value| (field, value)))
    {
        validate_frontmatter_scalar(field, value, false)?;
    }
    validate_selector(model, model_tier)
}

/// `getAgentDirectory` (`agentFileUtils.ts:70-83`) for the two writable
/// scopes. `flagSettings`/`policySettings`/built-ins/plugins refuse in legacy
/// and are not offered here.
pub fn agent_directory(source: AgentSource, cwd: &Path) -> Result<PathBuf> {
    match source {
        AgentSource::Project | AgentSource::Local => Ok(cwd.join(".claude").join("agents")),
        AgentSource::User => Ok(crate::config::codeness_home()
            .context("cannot locate the Rust config home for user agents")?
            .join("agents")),
        other => bail!("cannot write {} agents", other.label()),
    }
}

/// `validateAgentType` (`validateAgent.ts:15-33`), wizard messages verbatim.
pub fn validate_agent_type(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Agent type is required");
    }
    let valid = name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-')
        && name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
        && name
            .chars()
            .last()
            .is_some_and(|character| character.is_ascii_alphanumeric());
    if !valid {
        bail!(
            "Agent type must start and end with alphanumeric characters and contain only letters, numbers, and hyphens"
        );
    }
    if name.chars().count() < 3 {
        bail!("Agent type must be at least 3 characters long");
    }
    if name.chars().count() > 50 {
        bail!("Agent type must be at most 50 characters long");
    }
    Ok(())
}

fn agent_file_path(directory: &Path, agent_type: &str) -> PathBuf {
    directory.join(format!("{agent_type}.md"))
}

/// `saveAgentToFile` (`agentFileUtils.ts:183-220`). Create refuses to clobber
/// so the legacy `Agent file already exists:` sentence survives; `force` is the
/// Rust-only override.
#[allow(clippy::too_many_arguments)]
pub fn save_agent_to_file(
    source: AgentSource,
    cwd: &Path,
    agent_type: &str,
    when_to_use: &str,
    tools: Option<&[String]>,
    system_prompt: &str,
    color: Option<&str>,
    model: Option<&str>,
    model_tier: Option<ModelTier>,
    memory: Option<&str>,
    effort: Option<&str>,
    force: bool,
) -> Result<PathBuf> {
    validate_agent_type(agent_type)?;
    if when_to_use.trim().is_empty() {
        bail!("Description is required");
    }
    if system_prompt.trim().is_empty() {
        bail!("System prompt is required");
    }
    let contents = format_agent_as_markdown(
        agent_type,
        when_to_use,
        tools,
        system_prompt,
        color,
        model,
        model_tier,
        memory,
        effort,
    )?;
    let directory = agent_directory(source, cwd)?;
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("could not create {}", directory.display()))?;
    let path = agent_file_path(&directory, agent_type);
    let mut options = std::fs::OpenOptions::new();
    // `create` is required on BOTH arms: `create_new` implies it, but the
    // `force` arm only truncates. Without it `--force` on a path that does not
    // exist yet failed with the OS "file not found" error instead of creating
    // the agent file — the common case for `agents create --force`.
    options.write(true).create(true);
    if force {
        options.truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("Agent file already exists: {}", path.display())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not write {}", path.display()));
        }
    };
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

/// `updateAgentFile` (`agentFileUtils.ts:225-253`) for a file this process can
/// locate. The caller passes the full field set it wants the file to carry.
#[allow(clippy::too_many_arguments)]
pub fn update_agent_file(
    agent: &AgentDefinition,
    when_to_use: &str,
    tools: Option<&[String]>,
    system_prompt: &str,
    color: Option<&str>,
    model: Option<&str>,
    model_tier: Option<ModelTier>,
    memory: Option<&str>,
    effort: Option<&str>,
) -> Result<PathBuf> {
    if !matches!(
        agent.source,
        AgentSource::Project | AgentSource::Local | AgentSource::User
    ) {
        bail!("cannot edit {} agents", agent.source.label());
    }
    let directory = agent
        .base_dir
        .as_ref()
        .map(PathBuf::from)
        .context("agent has no base directory")?;
    let file_name = agent
        .filename
        .clone()
        .unwrap_or_else(|| agent.agent_type.clone());
    let path = agent_file_path(&directory, &file_name);
    let contents = format_agent_as_markdown(
        &agent.agent_type,
        when_to_use,
        tools,
        system_prompt,
        color,
        model,
        model_tier,
        memory,
        effort,
    )?;
    crate::fs_operations::write_file_sync_and_flush(
        &path,
        &contents,
        crate::fs_operations::TextEncoding::Utf8,
        None,
    )
    .map_err(anyhow::Error::from)?;
    Ok(path)
}

fn validate_selector(model: Option<&str>, tier: Option<ModelTier>) -> Result<()> {
    if model.is_some() && tier.is_some() {
        bail!("Choose either --model or --model-tier, not both");
    }
    if model
        .is_some_and(|id| id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        bail!("Agent model must be a non-empty ID without whitespace or control characters");
    }
    if let Some(model) = model
        && crate::model_tiers::is_reserved_legacy_family_name(model)
    {
        // A reserved name may be an explicitly configured alias. Keep its
        // reference in the file so subsequent setting changes take effect.
        let paths = crate::config::SettingsPaths::resolve()?;
        let effective = crate::config::load_settings_with_errors(
            &paths,
            &crate::config::enabled_setting_sources(),
            &crate::config::local_policy_sources(&paths),
            crate::plugins::plugin_settings_base().as_ref(),
        );
        let (name, _) = crate::model_tiers::split_context_suffix(model);
        if crate::model_tiers::configured_alias(&effective.settings, name).is_none() {
            bail!(
                "Agent model '{model}' is a retired model-family name; use --model-tier fast|balance|quality, a configured modelAliases key, or an exact deployment ID"
            );
        }
    }
    Ok(())
}

/// `deleteAgentFromFile` (`agentFileUtils.ts:258-275`): an absent file is not
/// an error.
pub fn delete_agent_file(agent: &AgentDefinition) -> Result<()> {
    if !matches!(
        agent.source,
        AgentSource::Project | AgentSource::Local | AgentSource::User
    ) {
        bail!("cannot delete {} agents", agent.source.label());
    }
    let Some(directory) = agent.base_dir.as_ref().map(PathBuf::from) else {
        bail!("agent has no base directory");
    };
    let file_name = agent
        .filename
        .clone()
        .unwrap_or_else(|| agent.agent_type.clone());
    let path = agent_file_path(&directory, &file_name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not delete {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::{format_agent_as_markdown, validate_agent_type, validate_frontmatter_scalar};

    #[test]
    fn agent_type_length_is_between_three_and_fifty_characters_inclusive() {
        assert!(validate_agent_type(&"a".repeat(2)).is_err());
        for length in 3..=50 {
            let agent_type = "a".repeat(length);
            assert!(
                validate_agent_type(&agent_type).is_ok(),
                "length {length} should be accepted"
            );
        }

        let too_long = "a".repeat(51);
        let error = validate_agent_type(&too_long).unwrap_err().to_string();
        assert_eq!(error, "Agent type must be at most 50 characters long");
    }

    #[test]
    fn frontmatter_control_characters_are_rejected_at_the_render_boundary() {
        let controls = (0..=0x9f)
            .filter_map(char::from_u32)
            .filter(|character| character.is_control())
            .chain(['\u{2028}', '\u{2029}']);
        for character in controls {
            let value = format!("safe{character}suffix");
            assert!(
                validate_frontmatter_scalar("name", &value, false).is_err(),
                "single-line scalar accepted U+{:04X}",
                character as u32
            );
            let rendered = format_agent_as_markdown(
                "test-agent",
                &value,
                None,
                "Prompt",
                None,
                None,
                None,
                None,
                None,
            );
            assert_eq!(
                rendered.is_ok(),
                matches!(character, '\r' | '\n'),
                "description boundary for U+{:04X}",
                character as u32
            );
        }
    }

    #[test]
    fn rendered_description_escapes_carriage_returns_and_newlines() {
        let rendered = format_agent_as_markdown(
            "test-agent",
            "First\r\nSecond",
            None,
            "Prompt",
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(rendered.contains("description: \"First\\r\\nSecond\"\n"));
        assert!(!rendered.contains('\r'));
        assert!(rendered.ends_with("Prompt\n"));
    }
}
