//! Shared terminal formatting helpers for `jj-spice` commands.

use std::io::Write;

use jj_cli::formatter::{Formatter, FormatterFactory};
use jj_lib::config::{ConfigLayer, ConfigSource};
use jj_spice_lib::forge::ChangeStatus;
use jj_spice_lib::protos::change_request::ForgeMeta;
use jj_spice_lib::protos::change_request::forge_meta::Forge as ForgeOneof;

use crate::commands::env::{OutputMode, SpiceEnv};

/// Default color rules for `jj-spice` output (modern mode).
///
/// Injected at [`ConfigSource::Default`] priority so users can override
/// any of these in their own jj config under `[colors]`.
///
/// Modern mode uses Powerline pill caps with background-colored inner text,
/// requiring the separate `"cap"` sub-label for the glyph transitions.
const SPICE_COLOR_DEFAULTS_MODERN: &str = r##"
[colors]
"spice bookmark" = "magenta"
"spice cr_id" = { fg = "yellow" }
"spice cr_title" = { fg = "default" }
"spice url" = { fg = "bright blue", underline = true }
"spice trunk" = "cyan"
"spice no_cr" = { fg = "bright black" }
"spice heading" = { bold = true }
"spice action_created" = { fg = "green" }
"spice action_retargeted" = { fg = "yellow" }
"spice action_unchanged" = { fg = "bright black" }
"spice status_open" = { fg = "#ffffff", bg = "#238636", bold = false }
"spice status_open cap" = { fg = "#238636", bg = "default", bold = false }
"spice status_draft" = { fg = "#ffffff", bg = "#555555", bold = false }
"spice status_draft cap" = { fg = "#555555", bg = "default", bold = false }
"spice status_closed" = { fg = "#ffffff", bg = "#DA3743", bold = false }
"spice status_closed cap" = { fg = "#DA3743", bg = "default", bold = false }
"spice status_merged" = { fg = "#ffffff", bg = "#A371F7", bold = false }
"spice status_merged cap" = { fg = "#A371F7", bg = "default", bold = false }
"spice status_unknown" = { fg = "#ffffff", bg = "bright black", bold = false }
"spice status_unknown cap" = { fg = "bright black", bg = "default", bold = false }
"spice current" = { fg = "green", bold = true }
"spice nearby" = { fg = "green", bold = true }
"spice rebase_warning" = { fg = "yellow", bold = true }
"##;

/// Default color rules for `jj-spice` output (classic mode).
///
/// Classic mode renders status as `[Open]` with foreground-only coloring,
/// so no `"cap"` sub-label or background colors are needed.
const SPICE_COLOR_DEFAULTS_CLASSIC: &str = r##"
[colors]
"spice bookmark" = "magenta"
"spice cr_id" = { fg = "yellow" }
"spice cr_title" = { fg = "default" }
"spice url" = { fg = "bright blue", underline = true }
"spice trunk" = "cyan"
"spice no_cr" = { fg = "bright black" }
"spice heading" = { bold = true }
"spice action_created" = { fg = "green" }
"spice action_retargeted" = { fg = "yellow" }
"spice action_unchanged" = { fg = "bright black" }
"spice status_open" = { fg = "#238636", bold = true }
"spice status_draft" = { fg = "#555555", bold = true }
"spice status_closed" = { fg = "#DA3743", bold = true }
"spice status_merged" = { fg = "#A371F7", bold = true }
"spice status_unknown" = { fg = "bright black", bold = true }
"spice current" = { fg = "green", bold = true }
"spice nearby" = { fg = "green", bold = true }
"spice rebase_warning" = { fg = "yellow", bold = true }
"##;

/// Left cap of a pill-shaped status badge (Powerline rounded glyph, modern mode).
pub(crate) const PILL_LEFT_MODERN: &str = "\u{e0b6}";
/// Right cap of a pill-shaped status badge (Powerline rounded glyph, modern mode).
pub(crate) const PILL_RIGHT_MODERN: &str = "\u{e0b4}";
/// Left bracket for status badge (classic mode).
pub(crate) const PILL_LEFT_CLASSIC: &str = "[";
/// Right bracket for status badge (classic mode).
pub(crate) const PILL_RIGHT_CLASSIC: &str = "]";

/// Build a [`FormatterFactory`] configured with spice color defaults.
///
/// Respects `--color=never` (via `env.ui.color()`) by falling back to plain text.
pub(crate) fn build_formatter_factory(
    env: &SpiceEnv,
) -> Result<FormatterFactory, Box<dyn std::error::Error>> {
    if env.ui.color() {
        let config = inject_color_defaults(env, env.output_mode)?;
        Ok(FormatterFactory::color(&config, false)?)
    } else {
        Ok(FormatterFactory::plain_text())
    }
}

/// Build a config stack with spice color defaults injected.
///
/// The defaults are added at [`ConfigSource::Default`] priority so any
/// user-defined `[colors]` rules take precedence. The set of defaults
/// depends on the active [`OutputMode`].
fn inject_color_defaults(
    env: &SpiceEnv,
    mode: OutputMode,
) -> Result<jj_lib::config::StackedConfig, Box<dyn std::error::Error>> {
    let mut config = env.config().clone();
    let defaults = match mode {
        OutputMode::Modern => SPICE_COLOR_DEFAULTS_MODERN,
        OutputMode::Classic => SPICE_COLOR_DEFAULTS_CLASSIC,
    };
    let layer = ConfigLayer::parse(ConfigSource::Default, defaults)?;
    config.add_layer(layer);
    Ok(config)
}

/// Write a hyperlink to the formatter.
///
/// In **modern** color mode, emits OSC 8 terminal hyperlinks
/// (`ESC]8;;URL ST <visible_text> ESC]8;; ST`) that modern terminals
/// render as clickable links. The visible text is styled with the `"url"`
/// label.
///
/// In **classic** mode (or plain-text mode), writes the visible text
/// followed by the URL in parentheses as a readable fallback.
pub(crate) fn write_hyperlink(
    fmt: &mut dyn Formatter,
    url: &str,
    text: &str,
    mode: OutputMode,
) -> std::io::Result<()> {
    if mode == OutputMode::Modern && fmt.maybe_color() {
        // OSC 8 opener: ESC ] 8 ; ; URL ST
        // ST (String Terminator) = ESC backslash
        {
            let mut raw = fmt.raw()?;
            write!(raw, "\x1b]8;;{url}\x1b\\")?;
        }
        // Visible text with label styling.
        fmt.push_label("url");
        write!(fmt, "{text}")?;
        fmt.pop_label();
        // OSC 8 closer: ESC ] 8 ; ; ST
        {
            let mut raw = fmt.raw()?;
            write!(raw, "\x1b]8;;\x1b\\")?;
        }
    } else {
        // Classic / plain-text fallback: visible text (URL)
        write!(fmt, "{text} ({url})")?;
    }
    Ok(())
}

/// Label and display text for a change request status badge.
pub(crate) fn status_badge_text(status: Option<ChangeStatus>) -> &'static str {
    match status {
        Some(ChangeStatus::Open) => "Open",
        Some(ChangeStatus::Closed) => "Closed",
        Some(ChangeStatus::Merged) => "Merged",
        Some(ChangeStatus::Draft) => "Draft",
        None => "?",
    }
}

/// Render a status badge.
///
/// In **modern** mode, renders a pill-shaped badge using Powerline rounded
/// glyphs with background-colored inner text and `"cap"` sub-labels for
/// the glyph transitions.
///
/// In **classic** mode, renders `[Status]` using foreground-only color
/// and ASCII brackets.
pub(crate) fn render_status_pill(
    fmt: &mut dyn Formatter,
    status: Option<ChangeStatus>,
    mode: OutputMode,
) -> std::io::Result<()> {
    let label = match status {
        Some(ChangeStatus::Open) => "status_open",
        Some(ChangeStatus::Closed) => "status_closed",
        Some(ChangeStatus::Merged) => "status_merged",
        Some(ChangeStatus::Draft) => "status_draft",
        None => "status_unknown",
    };
    let text = status_badge_text(status);

    fmt.push_label(label);

    match mode {
        OutputMode::Modern => {
            // Left cap: colored glyph on default background.
            fmt.push_label("cap");
            write!(fmt, "{PILL_LEFT_MODERN}")?;
            fmt.pop_label();

            // Inner text: white on colored background.
            write!(fmt, " {text} ")?;

            // Right cap: colored glyph on default background.
            fmt.push_label("cap");
            write!(fmt, "{PILL_RIGHT_MODERN}")?;
            fmt.pop_label();
        }
        OutputMode::Classic => {
            // Simple bracketed badge with fg-only color.
            write!(fmt, "{PILL_LEFT_CLASSIC}{text}{PILL_RIGHT_CLASSIC}")?;
        }
    }

    fmt.pop_label();
    Ok(())
}

/// Extract a display ID from stored [`ForgeMeta`].
pub(crate) fn format_meta_id(meta: &ForgeMeta) -> String {
    match &meta.forge {
        Some(ForgeOneof::Github(gh)) => gh.number.to_string(),
        Some(ForgeOneof::Gitlab(gl)) => format!("!{}", gl.iid),
        None => "?".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use jj_cli::formatter::FormatterFactory;
    use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
    use jj_spice_lib::protos::change_request::{GitHubMeta, GitLabMeta};

    use super::*;

    #[test]
    fn format_meta_id_gitlab() {
        let meta = ForgeMeta {
            forge: Some(ForgeOneof::Gitlab(GitLabMeta {
                id: 100,
                iid: 7,
                source_branch: String::new(),
                target_branch: String::new(),
                source_project_id: None,
                comment_id: None,
            })),
        };
        assert_eq!(format_meta_id(&meta), "!7");
    }

    #[test]
    fn format_meta_id_github_and_none() {
        let gh = ForgeMeta {
            forge: Some(ForgeOneof::Github(GitHubMeta {
                number: 42,
                source_branch: String::new(),
                target_branch: String::new(),
                source_repo: String::new(),
                target_repo: String::new(),
                graphql_id: String::new(),
                comment_id: None,
            })),
        };
        assert_eq!(format_meta_id(&gh), "42");
        assert_eq!(format_meta_id(&ForgeMeta { forge: None }), "?");
    }

    #[test]
    fn write_hyperlink_plain_text_fallback() {
        let factory = FormatterFactory::plain_text();
        let mut buf = Vec::new();
        {
            let mut fmt = factory.new_formatter(&mut buf);
            write_hyperlink(
                &mut *fmt,
                "https://github.com/o/r/pull/1",
                "o/r#1",
                OutputMode::Classic,
            )
            .unwrap();
        }
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "o/r#1 (https://github.com/o/r/pull/1)"
        );
    }

    #[test]
    fn write_hyperlink_modern_color_emits_osc8() {
        let mut config = StackedConfig::empty();
        config.add_layer(
            ConfigLayer::parse(ConfigSource::Default, SPICE_COLOR_DEFAULTS_MODERN).unwrap(),
        );
        let factory = FormatterFactory::color(&config, false).unwrap();
        let mut buf = Vec::new();
        {
            let mut fmt = factory.new_formatter(&mut buf);
            write_hyperlink(
                &mut *fmt,
                "https://github.com/o/r/pull/1",
                "o/r#1",
                OutputMode::Modern,
            )
            .unwrap();
        }
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("\x1b]8;;https://github.com/o/r/pull/1\x1b\\"));
        assert!(out.contains("o/r#1"));
        assert!(out.ends_with("\x1b]8;;\x1b\\"));
    }
}
