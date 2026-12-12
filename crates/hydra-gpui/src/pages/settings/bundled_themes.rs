//! Fork: the theme pack shipped with the app (`resources/themes/*.css`,
//! embedded in the exe) installed into the theme list in one click. Themes
//! are matched by name, so running it again updates them instead of adding
//! duplicates; the active theme stays active (and is re-applied).

use hydra_db::Db;
use hydra_theme::store::{self, Theme};

pub(super) const AUTHOR_ID: &str = "njOw0lVj";
pub(super) const AUTHOR_NAME: &str = "blaidq";
pub(super) const PREFIX: &str = "Blaidq V2.2";

macro_rules! themes {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../../../resources/themes/", $name, ".css")))),*]
    };
}

/// (file stem, CSS), sorted by name like the Electron fork's `readdir().sort()`.
pub(super) const THEMES: &[(&str, &str)] = themes![
    "Abyss",
    "Aurum",
    "Blueprint",
    "Ember",
    "Graphite",
    "Nebula",
    "Nexus",
    "Nordic",
    "Obsidian",
    "Phosphor",
    "Pixel",
    "Prism",
    "Sakura",
    "Synthwave",
    "Volt",
];

/// What an install did: how many themes it wrote, and the active one if it
/// was among them (its CSS changed, so it is applied again).
pub(super) struct Installed {
    pub count: usize,
    pub active: Option<Theme>,
}

/// Upserts every bundled theme by name: an existing one keeps its id,
/// `isActive`, `createdAt` and other fields; its code, author and
/// `updatedAt` are replaced.
pub(super) fn install(db: &Db) -> hydra_db::Result<Installed> {
    let existing = store::list(db);
    let mut active = None;
    for (stem, css) in THEMES {
        let name = format!("{PREFIX} {stem}");
        let theme = match existing.iter().find(|t| t.name == name) {
            Some(current) => {
                let mut theme = current.clone();
                theme.author = Some(AUTHOR_ID.to_string());
                theme.author_name = Some(AUTHOR_NAME.to_string());
                theme.code = (*css).to_string();
                theme.updated_at = store::now();
                theme
            }
            None => {
                let mut theme = store::new_custom_theme(&name, Some(AUTHOR_ID), Some(AUTHOR_NAME));
                theme.code = (*css).to_string();
                theme
            }
        };
        store::put(db, &theme)?;
        if theme.is_active {
            active = Some(theme);
        }
    }
    log::info!("[Themes] Installed {} bundled themes", THEMES.len());
    Ok(Installed {
        count: THEMES.len(),
        active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_upserts_by_name_and_keeps_active() {
        let dir = std::env::temp_dir().join(format!("hydra-bundled-themes-{}", uuid::Uuid::new_v4()));
        let db = Db::open(&dir).unwrap();

        let first = install(&db).unwrap();
        assert_eq!(first.count, THEMES.len());
        assert!(first.active.is_none());
        let themes = store::list(&db);
        assert_eq!(themes.len(), THEMES.len());
        let abyss = themes.iter().find(|t| t.name == "Blaidq V2.2 Abyss").unwrap();
        assert!(!abyss.is_store());
        assert!(abyss.code.len() > 1000);
        assert_eq!(abyss.author.as_deref(), Some(AUTHOR_ID));

        store::activate(&db, &abyss.id).unwrap();
        let second = install(&db).unwrap();
        assert_eq!(store::list(&db).len(), THEMES.len());
        assert_eq!(second.active.map(|t| t.id), Some(abyss.id.clone()));
        assert_eq!(store::active(&db).map(|t| t.id), Some(abyss.id.clone()));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
