---
title: Code Completions - Codoxa
description: Codoxa's code completions from language servers and edit predictions. Configure autocomplete behavior, snippets, and documentation display.
---

# Completions

Codoxa supports two sources for completions:

1. "Code Completions" provided by Language Servers (LSPs) automatically installed by Codoxa or via [Codoxa Language Extensions](languages.md).
2. "Edit Predictions" provided by Codoxa's own Zeta model or by external providers like [GitHub Copilot](#github-copilot).

## Language Server Code Completions {#code-completions}

When there is an appropriate language server available, Codoxa will provide completions of variable names, functions, and other symbols in the current file. You can disable these by adding the following to your Codoxa `settings.json` file:

```json [settings]
"show_completions_on_input": false
```

You can manually trigger completions with `ctrl-space` or by triggering the `editor::ShowCompletions` action from the command palette.

> Note: Using `ctrl-space` in Codoxa requires disabling the macOS global shortcut.
> Open **System Settings** > **Keyboard** > **Keyboard Shortcut**s >
> **Input Sources** and uncheck **Select the previous input source**.

For more information, see:

- [Configuring Supported Languages](./configuring-languages.md)
- [List of Codoxa Supported Languages](./languages.md)

## Edit Predictions {#edit-predictions}

Codoxa has built-in support for predicting multiple edits at a time [via Zeta](https://huggingface.co/zed-industries/zeta), Codoxa's open-source and open-data model.
Edit predictions appear as you type, and most of the time, you can accept them by pressing `tab`.

See the [edit predictions documentation](./ai/edit-prediction.md) for more information on how to setup and configure Codoxa's edit predictions.
