# CodeNess agent for Magpie

This local agent plugin adds CodeNess to Magpie's Agents page. Magpie can select a model or routing group and launch CodeNess with an isolated provider configuration.

## Install

Requirements:

- Build CodeNess and put `codeness.exe` on `PATH`.
- Use Magpie with agent-plugin support. Version `0.1.6569` is the tested target.
- Node.js is only needed for the adapter's tests.

From this repository's root:

```powershell
magpie plugin add .\integrations\magpie
```

Reopen Magpie's Agents page, select a configured model for CodeNess, then start a new session:

```powershell
magpie codeness run
```

Headless runs use the same launcher:

```powershell
magpie codeness run -p 'Explain the current directory without modifying files.'
```

An already-running session keeps its current model and settings. Start a new session after changing the model or effort in Magpie.

## Configuration

Magpie writes `~/.codeness/magpie.json` and launches CodeNess with `--settings <that file>` and `--model <selected model>`. The adapter preserves the selected model ID, including `provider/model` and `group/name` selectors.

The generated configuration uses the Anthropic Messages protocol at Magpie's gateway. Magpie translates it for the selected upstream provider. It requests a 128000-token output allowance through `CLAUDE_CODE_MAX_OUTPUT_TOKENS`. The effective upstream ceiling remains subject to the provider and Magpie model configuration.

The adapter supplies the gateway key, clears inherited cloud-routing switches and old bearer/custom-auth-header values for the CodeNess process, and leaves native provider profiles, Claude Code settings, permissions, hooks and workspace trust alone. Host-managed environment protection and managed policy remain in force.

`magpie.json` contains the gateway key. Treat it as a credential file and do not commit it.

Disconnect with:

```powershell
magpie codeness disconnect
```

## Local verification

Run the adapter contract tests without Magpie or model requests:

```powershell
node --test .\integrations\magpie\codeness.agent.test.js
```

The Windows process smoke uses disposable portable Magpie and CodeNess homes, a synthetic provider and loopback-only HTTP. Supply the existing executable paths and a writable scratch parent:

```powershell
python -I -B .\integrations\magpie\smoke.py --magpie D:\magpie\magpie.exe --codeness E:\claudex\test\cargo-target-codeness\debug\codeness.exe --scratch-root E:\claudex\test\tmp\opencode
```

It verifies plugin loading, model selections, CodeNess's HTTP model and gateway credentials, native provider preservation and disconnect restoration. It does not call a real upstream model.

## Model visibility

CodeNess uses Magpie's model catalogue. If a provider model is missing, expose it in Magpie and start a new CodeNess session:

```powershell
magpie models codeness
magpie provider models <provider> +<model>
```

Routing groups appear as one selectable routing policy. Their members appear individually when the provider exposes them.

## Packaging

This directory is a standalone local plugin package. Install it alongside CodeNess when this integration is required. It is not embedded in `codeness.exe`.

Contract reference: [Magpie agent plugins](https://github.com/yetone/magpie/blob/main/docs/reference.md#agent-plugins).
