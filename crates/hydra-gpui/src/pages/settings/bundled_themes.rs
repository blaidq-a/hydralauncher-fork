//! Fork: the theme pack shipped with the app (`resources/themes/*.css`,
//! embedded in the exe) installed into the theme list in one click. Themes
//! are matched by name, so running it again updates them instead of adding
//! duplicates; the active theme stays active (and is re-applied).

use std::sync::atomic::{AtomicBool, Ordering};

use hydra_db::{Batch, Db, keys};
use hydra_theme::store::{self, Theme};

// Fork: bundled Blaidq theme pack metadata and embedded CSS assets.
pub(super) const AUTHOR_ID: &str = "njOw0lVj";
pub(super) const AUTHOR_NAME: &str = "blaidq";
pub(super) const PREFIX: &str = "Blaidq V2.2";

static INSTALLING: AtomicBool = AtomicBool::new(false);

pub(super) fn is_installing() -> bool {
    INSTALLING.load(Ordering::Acquire)
}

pub(super) fn begin_install() -> bool {
    INSTALLING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub(super) fn finish_install() {
    INSTALLING.store(false, Ordering::Release);
}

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
    let mut batch = Batch::default();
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
        batch.put_in(keys::THEMES, &theme.id, &theme)?;
        if theme.is_active {
            active = Some(theme);
        }
    }
    // Commit every upsert together so a failed pack can't leave mixed versions.
    db.write(batch)?;
    log::info!("[Themes] Installed {} bundled themes", THEMES.len());
    Ok(Installed {
        count: THEMES.len(),
        active,
    })
}

/// Startup: rewrites the code of bundled themes already installed (same
/// name, bundled author) whose CSS differs from this build's, so theme
/// fixes reach users with an update. Other fields, such as `isActive`, are
/// kept, and nothing is added. Returns how many themes were rewritten.
pub(crate) fn refresh_installed(db: &Db) -> hydra_db::Result<usize> {
    let mut batch = Batch::default();
    let mut count = 0;
    for mut theme in store::list(db) {
        if theme.author.as_deref() != Some(AUTHOR_ID) {
            continue;
        }
        let Some((_, css)) = THEMES
            .iter()
            .find(|(stem, _)| theme.name == format!("{PREFIX} {stem}"))
        else {
            continue;
        };
        if theme.code == *css {
            continue;
        }
        theme.code = (*css).to_string();
        theme.updated_at = store::now();
        batch.put_in(keys::THEMES, &theme.id, &theme)?;
        count += 1;
    }
    if count > 0 {
        db.write(batch)?;
        log::info!("[Themes] Refreshed {count} bundled themes");
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rewrites_only_stale_bundled_themes() {
        let dir =
            std::env::temp_dir().join(format!("hydra-bundled-refresh-{}", uuid::Uuid::new_v4()));
        let db = Db::open(&dir).unwrap();
        install(&db).unwrap();
        assert_eq!(refresh_installed(&db).unwrap(), 0);

        let themes = store::list(&db);
        let mut nordic = themes
            .iter()
            .find(|t| t.name == "Blaidq V2.2 Nordic")
            .unwrap()
            .clone();
        nordic.code = "body { color: red; }".into();
        store::put(&db, &nordic).unwrap();
        store::activate(&db, &nordic.id).unwrap();
        // same name, someone else's: left alone
        let mut foreign = store::new_custom_theme("Blaidq V2.2 Volt", Some("someone"), None);
        foreign.code = "x".into();
        store::put(&db, &foreign).unwrap();

        assert_eq!(refresh_installed(&db).unwrap(), 1);
        let refreshed = store::get(&db, &nordic.id).unwrap();
        assert!(refreshed.code.len() > 1000);
        assert!(refreshed.is_active);
        assert_eq!(store::get(&db, &foreign.id).unwrap().code, "x");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_upserts_by_name_and_keeps_active() {
        let dir =
            std::env::temp_dir().join(format!("hydra-bundled-themes-{}", uuid::Uuid::new_v4()));
        let db = Db::open(&dir).unwrap();

        let first = install(&db).unwrap();
        assert_eq!(first.count, THEMES.len());
        assert!(first.active.is_none());
        let themes = store::list(&db);
        assert_eq!(themes.len(), THEMES.len());
        let abyss = themes
            .iter()
            .find(|t| t.name == "Blaidq V2.2 Abyss")
            .unwrap();
        assert!(!abyss.is_store());
        assert!(abyss.code.len() > 1000);
        assert_eq!(abyss.author.as_deref(), Some(AUTHOR_ID));
        assert_eq!(abyss.author_name.as_deref(), Some(AUTHOR_NAME));
        let original_created_at = abyss.created_at.clone();

        // Simulate an older version of the theme and an unrelated user theme.
        let mut stale = abyss.clone();
        stale.code = "body { color: red; }".into();
        stale.author = Some("old".into());
        store::put(&db, &stale).unwrap();

        let other = store::new_custom_theme("My Own Theme", None, None);
        store::put(&db, &other).unwrap();

        store::activate(&db, &abyss.id).unwrap();
        let second = install(&db).unwrap();
        assert_eq!(store::list(&db).len(), THEMES.len() + 1);
        assert_eq!(second.active.map(|t| t.id), Some(abyss.id.clone()));
        let refreshed = store::get(&db, &abyss.id).unwrap();
        assert_eq!(refreshed.created_at, original_created_at);
        assert_eq!(refreshed.author.as_deref(), Some(AUTHOR_ID));
        assert_eq!(refreshed.author_name.as_deref(), Some(AUTHOR_NAME));
        assert!(refreshed.code.len() > 1000);
        assert_eq!(store::active(&db).map(|t| t.id), Some(abyss.id.clone()));
        assert!(store::get(&db, &other.id).is_some());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_list_matches_resources_dir_and_parses() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/themes");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let path = e.path();
                (path.extension().and_then(|s| s.to_str()) == Some("css"))
                    .then(|| path.file_stem()?.to_str().map(str::to_string))
                    .flatten()
            })
            .collect();
        on_disk.sort();
        let embedded: Vec<String> = THEMES.iter().map(|(name, _)| (*name).to_string()).collect();
        assert_eq!(embedded, on_disk);
        for (name, css) in THEMES {
            assert!(!css.trim().is_empty(), "{name}.css is empty");
            let sheet = hydra_theme::css::parse(css);
            assert!(
                !sheet.rules.is_empty(),
                "{name}.css produced no parsed CSS rules"
            );
        }
    }
}
