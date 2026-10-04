//! The color themes VS Code extensions contribute (`contributes.themes`),
//! loaded by the host the way VS Code loads them and converted to Zed's theme
//! format by the editor's own VS Code theme importer.

use std::path::Path;

use gpui::{App, SharedString};
use native_osscode_manifest::Manifest;
use native_osscode_theme::color_theme::{ColorTheme, UiTheme};
use theme::ThemeRegistry;
use theme_importer::vscode::{VsCodeTheme, VsCodeThemeConverter, VsCodeTokenColor};
use theme_importer::{ThemeAppearanceJson, ThemeMetadata};
use theme_settings::{ThemeContent, ThemeFamilyContent};

/// Themes one extension may contribute; a manifest is untrusted.
const MAX_THEMES_PER_EXTENSION: usize = 64;
/// Token rules kept per theme, and characters of a theme's name.
const MAX_TOKEN_RULES: usize = 5_000;
const MAX_NAME_CHARACTERS: usize = 128;

/// A VS Code theme as the importer reads it: the host's resolved colors
/// (`include` chains followed, defaults applied) and its token rules. A rule
/// the importer cannot read is dropped, not the theme.
fn vscode_theme(theme: &ColorTheme) -> anyhow::Result<VsCodeTheme> {
    let colors: serde_json::Map<String, serde_json::Value> = theme
        .colors
        .iter()
        .map(|(id, color)| (id.clone(), serde_json::Value::String(color.to_string())))
        .collect();
    let mut converted: VsCodeTheme = serde_json::from_value(serde_json::json!({
        "name": theme.label,
        "colors": colors,
        "tokenColors": [],
    }))?;
    converted.token_colors = theme
        .token_colors
        .iter()
        .take(MAX_TOKEN_RULES)
        .filter_map(|rule| serde_json::from_value::<VsCodeTokenColor>(rule.clone()).ok())
        .collect();
    Ok(converted)
}

/// The Zed themes of the extension in `directory`, with the problems met
/// (a theme that cannot be loaded does not stop the others).
pub(crate) fn extension_themes(
    directory: &Path,
    manifest: &Manifest,
) -> (Vec<ThemeContent>, Vec<String>) {
    let mut themes = Vec::new();
    let mut problems = Vec::new();
    let Some(contributions) = manifest
        .contributes
        .get("themes")
        .and_then(|value| value.as_array())
    else {
        return (themes, problems);
    };
    for contribution in contributions.iter().take(MAX_THEMES_PER_EXTENSION) {
        let loaded = ColorTheme::load(directory, contribution)
            .map_err(anyhow::Error::from)
            .and_then(|theme| {
                let appearance = match theme.ui_theme {
                    UiTheme::Light | UiTheme::HighContrastLight => ThemeAppearanceJson::Light,
                    UiTheme::Dark | UiTheme::HighContrastDark => ThemeAppearanceJson::Dark,
                };
                let metadata = ThemeMetadata {
                    name: theme.label.chars().take(MAX_NAME_CHARACTERS).collect(),
                    file_name: String::new(),
                    appearance,
                };
                VsCodeThemeConverter::new(vscode_theme(&theme)?, metadata, Default::default())
                    .convert()
            });
        match loaded {
            Ok(theme) => themes.push(theme),
            Err(error) => problems.push(format!("a theme of {}: {error:#}", manifest.id())),
        }
    }
    (themes, problems)
}

/// Registers the themes of the extension in `directory`; returns their names.
/// A theme named like one already registered (a built-in, another
/// extension's) is registered as `Name (publisher.extension)`: replacing it
/// would also delete it when this extension is reloaded.
pub(crate) fn register(directory: &Path, manifest: &Manifest, cx: &mut App) -> Vec<SharedString> {
    let (mut themes, problems) = extension_themes(directory, manifest);
    let registry = ThemeRegistry::default_global(cx);
    for theme in &mut themes {
        if registry.get(&theme.name).is_ok() {
            theme.name = format!("{} ({})", theme.name, manifest.id());
        }
    }
    for problem in problems {
        log::error!("{problem}");
    }
    if themes.is_empty() {
        return Vec::new();
    }
    let names = themes
        .iter()
        .map(|theme| SharedString::from(theme.name.clone()))
        .collect();
    let family = ThemeFamilyContent {
        name: manifest.id().to_string(),
        author: manifest.id().to_string(),
        themes,
    };
    let loaded = serde_json::to_vec(&family)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| theme_settings::load_user_theme(&registry, &bytes));
    match loaded {
        Ok(()) => names,
        Err(error) => {
            log::error!("the themes of {}: {error:#}", manifest.id());
            Vec::new()
        }
    }
}

pub(crate) fn unregister(names: &[SharedString], cx: &mut App) {
    if !names.is_empty() {
        ThemeRegistry::default_global(cx).remove_user_themes(names);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::path::PathBuf;

    /// An extension folder with three themes (one missing), removed on drop.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(tag: &str) -> Self {
            Self::named(tag, "pack")
        }

        fn named(tag: &str, name: &str) -> Self {
            let directory =
                std::env::temp_dir().join(format!("codoxa-themes-{tag}-{}", std::process::id()));
            std::fs::remove_dir_all(&directory).ok();
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("package.json"),
                &r#"{ "name": "NAME", "publisher": "acme", "version": "1.0.0",
                     "engines": { "vscode": "^1.80.0" },
                     "contributes": { "themes": [
                       { "label": "Acme Dark", "uiTheme": "vs-dark", "path": "./dark.json" },
                       { "label": "Acme Missing", "uiTheme": "vs-dark", "path": "./missing.json" },
                       { "label": "Acme Light", "uiTheme": "vs", "path": "./light.json" }
                     ] } }"#
                    .replace("NAME", name),
            )
            .unwrap();
            // JSON with comments and a rule the importer cannot read.
            std::fs::write(
                directory.join("dark.json"),
                r##"{ // comment
                     "colors": { "editor.background": "#101010", "editor.foreground": "#eeeeee" },
                     "tokenColors": [
                       { "scope": ["comment"], "settings": { "foreground": "#888888", "fontStyle": "italic" } },
                       { "scope": 7, "settings": { "foreground": 5 } }
                     ] }"##,
            )
            .unwrap();
            std::fs::write(
                directory.join("light.json"),
                r##"{ "colors": { "editor.background": "#ffffff" }, "tokenColors": [] }"##,
            )
            .unwrap();
            Self(directory)
        }

        fn manifest(&self) -> Manifest {
            Manifest::load(&self.0).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn a_missing_theme_does_not_stop_the_others() {
        let fixture = Fixture::new("convert");
        let (themes, problems) = extension_themes(&fixture.0, &fixture.manifest());
        let names: Vec<_> = themes.iter().map(|theme| theme.name.as_str()).collect();
        assert_eq!(names, ["Acme Dark", "Acme Light"]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("acme.pack"), "{problems:?}");
        assert!(matches!(
            themes[0].appearance,
            theme::AppearanceContent::Dark
        ));
        assert!(matches!(
            themes[1].appearance,
            theme::AppearanceContent::Light
        ));
        let background = themes[0].style.colors.editor_background.clone();
        assert_eq!(
            background.as_deref().map(str::to_lowercase),
            Some("#101010".into())
        );
        let comment = themes[0]
            .style
            .syntax
            .get("comment")
            .expect("the comment rule is kept");
        assert_eq!(
            comment.color.as_deref().map(str::to_lowercase),
            Some("#888888".into())
        );
    }

    #[gpui::test]
    fn themes_are_selectable_once_registered_and_gone_once_removed(cx: &mut TestAppContext) {
        let fixture = Fixture::new("register");
        cx.update(|cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            let names = register(&fixture.0, &fixture.manifest(), cx);
            assert_eq!(names.len(), 2);
            let registry = ThemeRegistry::global(cx);
            let dark = registry.get("Acme Dark").expect("registered");
            assert_eq!(dark.appearance(), theme::Appearance::Dark);
            assert!(registry.get("Acme Light").is_ok());
            assert!(registry.get("Acme Missing").is_err());
            unregister(&names, cx);
            assert!(registry.get("Acme Dark").is_err());
        });
    }

    #[gpui::test]
    fn a_theme_never_replaces_another_one_and_removing_it_keeps_the_other(cx: &mut TestAppContext) {
        let first = Fixture::named("first", "pack");
        let second = Fixture::named("second", "other");
        cx.update(|cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            let first_names = register(&first.0, &first.manifest(), cx);
            let second_names = register(&second.0, &second.manifest(), cx);
            assert_eq!(first_names[0].as_ref(), "Acme Dark");
            assert_eq!(second_names[0].as_ref(), "Acme Dark (acme.other)");
            let registry = ThemeRegistry::global(cx);
            unregister(&second_names, cx);
            assert!(
                registry.get("Acme Dark").is_ok(),
                "the first extension's theme stays"
            );
            assert!(registry.get("Acme Dark (acme.other)").is_err());
        });
    }

    #[test]
    fn high_contrast_themes_follow_their_base() {
        let fixture = Fixture::new("contrast");
        let manifest = std::fs::read_to_string(fixture.0.join("package.json"))
            .unwrap()
            .replace("\"vs-dark\"", "\"hc-black\"")
            .replace("\"vs\"", "\"hc-light\"");
        std::fs::write(fixture.0.join("package.json"), manifest).unwrap();
        let (themes, _) = extension_themes(&fixture.0, &fixture.manifest());
        assert!(matches!(
            themes[0].appearance,
            theme::AppearanceContent::Dark
        ));
        assert!(matches!(
            themes[1].appearance,
            theme::AppearanceContent::Light
        ));
    }

    #[test]
    fn a_manifest_cannot_register_more_themes_than_the_cap() {
        let fixture = Fixture::new("cap");
        let many: Vec<_> = (0..MAX_THEMES_PER_EXTENSION + 10)
            .map(|index| {
                serde_json::json!({ "label": format!("T{index}"), "uiTheme": "vs", "path": "./light.json" })
            })
            .collect();
        let manifest = serde_json::json!({
            "name": "pack", "publisher": "acme", "version": "1.0.0",
            "engines": { "vscode": "^1.80.0" }, "contributes": { "themes": many }
        });
        std::fs::write(fixture.0.join("package.json"), manifest.to_string()).unwrap();
        let (themes, _) = extension_themes(&fixture.0, &fixture.manifest());
        assert_eq!(themes.len(), MAX_THEMES_PER_EXTENSION);
    }
}
