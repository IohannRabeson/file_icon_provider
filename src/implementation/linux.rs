use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

use crate::Icon;
use gio::glib::{KeyFile, KeyFileFlags};
use log::{error, warn};

fn read_key_file(path: &Path) -> Option<KeyFile> {
    let key_file = KeyFile::new();

    key_file.load_from_file(path, KeyFileFlags::NONE).ok()?;

    Some(key_file)
}

fn read_key_file_string(path: &Path, group: &str, key: &str) -> Option<String> {
    read_key_file(path)?
        .string(group, key)
        .ok()
        .map(String::from)
}

fn read_kde_icon_theme(path: &Path) -> Option<String> {
    use ini_core::{Item, Parser};

    let content = fs::read_to_string(path).ok()?;
    let mut in_icons_section = false;

    Parser::new(&content).find_map(|item| match item {
        Item::Section(name) => {
            in_icons_section = name == "Icons";
            None
        }
        Item::Property(key, Some(value))
            if in_icons_section
                && key
                    .strip_prefix("Theme")
                    .is_some_and(|flags| flags.is_empty() || flags.starts_with("[$")) =>
        {
            Some(value.trim().to_owned())
        }
        _ => None,
    })
}

fn icon_theme_name() -> Option<String> {
    use gio::{Settings, SettingsBackend, SettingsSchemaSource, prelude::SettingsExt};

    let settings = SettingsSchemaSource::default()
        .and_then(|source| source.lookup("org.gnome.desktop.interface", true))
        .map(|schema| Settings::new_full(&schema, None::<&SettingsBackend>, None));
    let config_directory = gio::glib::user_config_dir();

    settings
        .as_ref()
        .and_then(|settings| settings.user_value("icon-theme"))
        .and_then(|value| value.get::<String>())
        .or_else(|| {
            ["gtk-3.0/settings.ini", "gtk-4.0/settings.ini"]
                .into_iter()
                .find_map(|file| {
                    read_key_file_string(
                        &config_directory.join(file),
                        "Settings",
                        "gtk-icon-theme-name",
                    )
                })
        })
        .or_else(|| read_kde_icon_theme(&config_directory.join("kdeglobals")))
        .or_else(|| settings.map(|settings| settings.string("icon-theme").into()))
}

fn icon_base_directories() -> Vec<PathBuf> {
    let mut directories = vec![
        gio::glib::home_dir().join(".icons"),
        gio::glib::user_data_dir().join("icons"),
    ];

    directories.extend(
        gio::glib::system_data_dirs()
            .into_iter()
            .map(|directory| directory.join("icons")),
    );
    directories.push(PathBuf::from("/usr/share/pixmaps"));
    directories
}

const IMAGE_EXTENSIONS: [&str; 3] = ["png", "svg", "xpm"];

fn find_image(directory: &Path, name: &str) -> Option<PathBuf> {
    IMAGE_EXTENSIONS
        .into_iter()
        .map(|extension| directory.join(format!("{name}.{extension}")))
        .find(|path| path.is_file())
}

struct ThemeDirectory {
    name: String,
    min_size: u32,
    max_size: u32,
}

impl ThemeDirectory {
    fn parse(index: &KeyFile, name: &str) -> Option<Self> {
        let number = |key: &str| {
            index
                .integer(name, key)
                .ok()
                .and_then(|value| u32::try_from(value).ok())
        };
        let size = number("Size")?;

        if number("Scale").unwrap_or(1) != 1 {
            return None;
        }

        let (min_size, max_size) = match index.string(name, "Type").ok().as_deref() {
            Some("Fixed") => (size, size),
            Some("Scalable") => (
                number("MinSize").unwrap_or(size),
                number("MaxSize").unwrap_or(size),
            ),
            _ => {
                let threshold = number("Threshold").unwrap_or(2);

                (size.saturating_sub(threshold), size + threshold)
            }
        };

        Some(Self {
            name: name.to_owned(),
            min_size,
            max_size,
        })
    }

    fn distance(&self, size: u32) -> u32 {
        if size < self.min_size {
            self.min_size - size
        } else {
            size.saturating_sub(self.max_size)
        }
    }
}

struct Theme {
    index_path: PathBuf,
    paths: Vec<PathBuf>,
    directories: Vec<ThemeDirectory>,
    parents: Vec<String>,
}

impl Theme {
    fn load(name: &str, base_directories: &[PathBuf]) -> Option<Self> {
        let paths: Vec<PathBuf> = base_directories
            .iter()
            .map(|directory| directory.join(name))
            .filter(|path| path.is_dir())
            .collect();
        let (index_path, index) = paths.iter().find_map(|path| {
            let index_path = path.join("index.theme");

            read_key_file(&index_path).map(|index| (index_path, index))
        })?;

        index.set_list_separator(b','.into());

        let list = |key: &str| -> Vec<String> {
            index
                .string_list("Icon Theme", key)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().trim())
                        .filter(|item| !item.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        let directories = list("Directories")
            .iter()
            .filter_map(|directory| ThemeDirectory::parse(&index, directory))
            .collect();

        Some(Self {
            index_path,
            paths,
            directories,
            parents: list("Inherits"),
        })
    }

    fn load_with_parents(name: &str, base_directories: &[PathBuf]) -> Vec<Self> {
        const FALLBACK_THEME: &str = "hicolor";

        let mut themes = Vec::new();
        let mut visited = BTreeSet::from([FALLBACK_THEME.to_owned()]);
        let mut pending = vec![name.to_owned()];

        while let Some(name) = pending.pop() {
            if visited.insert(name.clone())
                && let Some(theme) = Self::load(&name, base_directories)
            {
                pending.extend(theme.parents.iter().rev().cloned());
                themes.push(theme);
            }
        }

        themes.extend(Self::load(FALLBACK_THEME, base_directories));
        themes
    }

    fn find_image(&self, name: &str, size: u32) -> Option<PathBuf> {
        let mut best: Option<(u32, PathBuf)> = None;

        for directory in &self.directories {
            let distance = directory.distance(size);

            if best
                .as_ref()
                .is_some_and(|(best_distance, _)| *best_distance <= distance)
            {
                continue;
            }

            if let Some(path) = self
                .paths
                .iter()
                .find_map(|path| find_image(&path.join(&directory.name), name))
            {
                if distance == 0 {
                    return Some(path);
                }

                best = Some((distance, path));
            }
        }

        best.map(|(_, path)| path)
    }
}

fn find_themed_icon_path(
    names: &[impl AsRef<str>],
    size: u16,
    themes: &[Theme],
    base_directories: &[PathBuf],
) -> Option<PathBuf> {
    themes
        .iter()
        .flat_map(|theme| names.iter().map(move |name| (theme, name.as_ref())))
        .find_map(|(theme, name)| theme.find_image(name, u32::from(size)))
        .or_else(|| {
            names.iter().find_map(|name| {
                base_directories
                    .iter()
                    .find_map(|directory| find_image(directory, name.as_ref()))
            })
        })
}

struct CachedThemes {
    theme_name: String,
    base_directories: Vec<PathBuf>,
    modification_times: Vec<Option<SystemTime>>,
    themes: Arc<[Theme]>,
}

impl CachedThemes {
    fn modification_times(
        base_directories: &[PathBuf],
        themes: &[Theme],
    ) -> Vec<Option<SystemTime>> {
        base_directories
            .iter()
            .chain(themes.iter().map(|theme| &theme.index_path))
            .map(|path| {
                fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
            })
            .collect()
    }

    fn is_valid_for(&self, theme_name: &str, base_directories: &[PathBuf]) -> bool {
        self.theme_name == theme_name
            && self.base_directories == base_directories
            && self.modification_times == Self::modification_times(base_directories, &self.themes)
    }
}

struct ThemeCache(Mutex<Option<CachedThemes>>);

impl ThemeCache {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn load(&self, theme_name: &str, base_directories: &[PathBuf]) -> Arc<[Theme]> {
        if let Some(cached) = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|cached| cached.is_valid_for(theme_name, base_directories))
        {
            return Arc::clone(&cached.themes);
        }

        let themes: Arc<[Theme]> = Theme::load_with_parents(theme_name, base_directories).into();

        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(CachedThemes {
            theme_name: theme_name.to_owned(),
            base_directories: base_directories.to_vec(),
            modification_times: CachedThemes::modification_times(base_directories, &themes),
            themes: Arc::clone(&themes),
        });
        themes
    }
}

fn find_themed_icon(names: &[impl AsRef<str>], size: u16) -> Option<Icon> {
    static THEME_CACHE: ThemeCache = ThemeCache::new();

    let theme_name = icon_theme_name().unwrap_or_else(|| String::from("Adwaita"));
    let base_directories = icon_base_directories();
    let themes = THEME_CACHE.load(&theme_name, &base_directories);

    find_themed_icon_path(names, size, &themes, &base_directories)
        .and_then(|path| load_icon(&path, size))
}

fn strip_image_extension(icon_name: &str) -> &str {
    IMAGE_EXTENSIONS
        .into_iter()
        .find_map(|extension| icon_name.strip_suffix(extension)?.strip_suffix('.'))
        .unwrap_or(icon_name)
}

fn find_desktop_file_icon(path: &Path, size: u16) -> Option<Icon> {
    let icon = read_key_file_string(path, "Desktop Entry", "Icon")?;

    if Path::new(&icon).is_absolute() {
        load_icon(Path::new(&icon), size)
    } else {
        find_themed_icon(&[strip_image_extension(&icon)], size)
    }
}

fn load_icon(icon_path: &Path, size: u16) -> Option<Icon> {
    use gdk_pixbuf::Pixbuf;

    let pixbuf = match Pixbuf::from_file_at_size(icon_path, i32::from(size), i32::from(size)) {
        Ok(pixbuf) => pixbuf,
        Err(error) => {
            warn!("Failed to load icon {}: {error}", icon_path.display());
            return None;
        }
    };
    let pixbuf = if pixbuf.has_alpha() {
        pixbuf
    } else {
        pixbuf.add_alpha(false, 0, 0, 0).ok()?
    };
    let width = u32::try_from(pixbuf.width()).ok()?;
    let height = u32::try_from(pixbuf.height()).ok()?;
    let rowstride = usize::try_from(pixbuf.rowstride()).ok()?;
    let row_length = usize::try_from(width).ok()? * 4;
    let pixels = pixbuf
        .read_pixel_bytes()
        .chunks(rowstride)
        .map(|row| row.get(..row_length))
        .collect::<Option<Vec<_>>>()?
        .concat();

    Some(Icon {
        width,
        height,
        pixels,
    })
}

pub(crate) fn get_file_icon(path: impl AsRef<Path>, size: u16) -> Option<Icon> {
    use gio::{
        Cancellable, File, FileIcon, FileQueryInfoFlags, ThemedIcon,
        prelude::{Cast, FileExt},
    };

    let path = path.as_ref();

    if path.extension() == Some(OsStr::new("desktop"))
        && let Some(icon) = find_desktop_file_icon(path, size)
    {
        return Some(icon);
    }

    let file = File::for_path(path);
    let file_info = match file.query_info(
        "standard::icon",
        FileQueryInfoFlags::NONE,
        None::<&Cancellable>,
    ) {
        Ok(file_info) => file_info,
        Err(error) => {
            error!("Can't get file info: {error}");
            return None;
        }
    };
    let Some(icon) = file_info.icon() else {
        error!("Unable to get file icon");
        return None;
    };

    if let Some(icon) = icon.dynamic_cast_ref::<FileIcon>() {
        let Some(icon_path) = icon.file().path() else {
            error!("Icon file has no local path");
            return None;
        };

        return load_icon(&icon_path, size);
    }

    let Some(icon) = icon.dynamic_cast_ref::<ThemedIcon>() else {
        error!("Unsupported icon type");
        return None;
    };

    find_themed_icon(&icon.names(), size)
}

pub(crate) struct Provider<T: Clone> {
    icon_size: u16,
    converter: fn(Icon) -> T,
    icons_cache: RefCell<BTreeMap<String, T>>,
}

impl<T: Clone> Provider<T> {
    #[allow(clippy::unnecessary_wraps)]
    pub fn new(icon_size: u16, converter: fn(Icon) -> T) -> Option<Self> {
        Some(Self {
            icon_size,
            converter,
            icons_cache: RefCell::new(BTreeMap::new()),
        })
    }

    pub fn get_file_icon(&self, path: impl AsRef<Path>) -> Option<T> {
        let path = path.as_ref();

        if path.is_dir()
            || path.is_symlink()
            || path
                .metadata()
                .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
        {
            return get_file_icon(path, self.icon_size).map(self.converter);
        }

        match path.extension().and_then(OsStr::to_str) {
            Some("desktop") | None => get_file_icon(path, self.icon_size).map(self.converter),
            Some(extension) => match self.icons_cache.borrow_mut().entry(extension.to_owned()) {
                std::collections::btree_map::Entry::Vacant(vacant_entry) => Some(
                    vacant_entry
                        .insert(get_file_icon(path, self.icon_size).map(self.converter)?)
                        .clone(),
                ),
                std::collections::btree_map::Entry::Occupied(occupied_entry) => {
                    Some(occupied_entry.get().clone())
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Provider, Theme, ThemeCache, find_themed_icon_path, get_file_icon, read_kde_icon_theme,
        read_key_file_string, strip_image_extension,
    };
    use rstest::rstest;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, path::PathBuf, rc::Rc};
    use temp_dir_builder::{TempDirectory, TempDirectoryBuilder};

    #[rstest]
    fn test_icon_size_and_buffer(
        #[values(16, 32, 48, 64)] size: u16,
        #[values(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            std::env::current_exe().expect("current executable"),
            std::env::home_dir().expect("home directory"),
        )]
        path: PathBuf,
    ) {
        let icon = get_file_icon(&path, size).expect("icon");

        assert_eq!(icon.width.max(icon.height), u32::from(size));
        assert_eq!(
            icon.pixels.len(),
            usize::try_from(icon.width * icon.height * 4).expect("buffer length")
        );
    }

    #[rstest]
    #[case::executables_are_not_cached(0o755, false)]
    #[case::regular_files_are_cached(0o644, true)]
    fn test_cache_by_extension(#[case] mode: u32, #[case] shared: bool) {
        let directory = std::env::temp_dir().join(format!(
            "file_icon_provider_{}_{mode:o}",
            std::process::id()
        ));
        let first_path = directory.join("first.sh");
        let second_path = directory.join("second.sh");
        let provider = Provider::new(32, Rc::new).expect("create provider");

        fs::create_dir_all(&directory).expect("create directory");
        for path in [&first_path, &second_path] {
            fs::write(path, "#!/bin/sh\n").expect("write file");
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set permissions");
        }
        let first = provider.get_file_icon(&first_path).expect("first icon");
        let second = provider.get_file_icon(&second_path).expect("second icon");
        let _ = fs::remove_dir_all(&directory);

        assert_eq!(Rc::ptr_eq(&first, &second), shared);
    }

    fn write_temporary_file(name: &str, content: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("file_icon_provider_{}", std::process::id()));
        let path = directory.join(name);

        fs::create_dir_all(&directory).expect("create directory");
        fs::write(&path, content).expect("write file");
        path
    }

    #[rstest]
    #[case::plain_key("[Icons]\nTheme=breeze\n", Some("breeze"))]
    #[case::expand_flag("[Icons]\nTheme[$e]=breeze-dark\n", Some("breeze-dark"))]
    #[case::nested_groups(
        "[Colors:View][Inactive]\nBackgroundNormal=239,240,241\n\n[Icons]\nTheme=breeze\n",
        Some("breeze")
    )]
    #[case::other_section("[General]\nTheme=breeze\n", None)]
    #[case::similar_key("[Icons]\nThemeName=breeze\n", None)]
    fn test_read_kde_icon_theme(#[case] content: &str, #[case] expected: Option<&str>) {
        let path = write_temporary_file(&format!("kdeglobals_{}", content.len()), content);

        assert_eq!(read_kde_icon_theme(&path).as_deref(), expected);
    }

    #[test]
    fn test_read_desktop_file_icon_with_escapes() {
        let path = write_temporary_file(
            "escapes.desktop",
            "[Desktop Entry]\nName=Test\nIcon=/opt/my\\sapp/icon.png\n",
        );

        assert_eq!(
            read_key_file_string(&path, "Desktop Entry", "Icon").as_deref(),
            Some("/opt/my app/icon.png")
        );
    }

    #[rstest::fixture]
    fn icon_themes() -> TempDirectory {
        let mut builder = TempDirectoryBuilder::default();

        builder.add_text_file(
            "icons/hicolor/index.theme",
            "[Icon Theme]\nName=Hicolor\nDirectories=48x48/apps\n\n[48x48/apps]\nSize=48\n",
        );
        builder.add_empty_file("icons/hicolor/48x48/apps/only-hicolor.png");
        builder.add_empty_file("icons/hicolor/48x48/apps/shared.png");
        builder.add_text_file(
            "icons/grandparent/index.theme",
            "[Icon Theme]\nName=Grandparent\nDirectories=scalable/apps\n\n\
             [scalable/apps]\nSize=48\nType=Scalable\nMinSize=8\nMaxSize=512\n",
        );
        builder.add_empty_file("icons/grandparent/scalable/apps/deep.svg");
        builder.add_empty_file("icons/grandparent/scalable/apps/shared.svg");
        builder.add_text_file(
            "icons/parent/index.theme",
            "[Icon Theme]\nName=Parent\nInherits=hicolor,grandparent\nDirectories=\n",
        );
        builder.add_text_file(
            "icons/child/index.theme",
            "[Icon Theme]\nName=Child\nInherits=parent\nDirectories=16x16/apps,32x32/apps\n\n\
             [16x16/apps]\nSize=16\nType=Fixed\n\n[32x32/apps]\nSize=32\nType=Fixed\n",
        );
        builder.add_empty_file("icons/child/16x16/apps/sized.png");
        builder.add_empty_file("icons/child/32x32/apps/sized.png");
        builder.add_empty_file("icons/plain.png");
        builder.build().expect("create icon themes")
    }

    #[rstest]
    #[case::exact_size(&["sized"], 32, Some("child/32x32/apps/sized.png"))]
    #[case::closest_size_below(&["sized"], 20, Some("child/16x16/apps/sized.png"))]
    #[case::closest_size_above(&["sized"], 64, Some("child/32x32/apps/sized.png"))]
    #[case::grandparent_theme(&["deep"], 32, Some("grandparent/scalable/apps/deep.svg"))]
    #[case::hicolor_is_searched_last(&["shared"], 48, Some("grandparent/scalable/apps/shared.svg"))]
    #[case::hicolor_fallback(&["only-hicolor"], 48, Some("hicolor/48x48/apps/only-hicolor.png"))]
    #[case::themes_before_names(&["deep", "sized"], 32, Some("child/32x32/apps/sized.png"))]
    #[case::next_name(&["missing", "deep"], 32, Some("grandparent/scalable/apps/deep.svg"))]
    #[case::plain_image_fallback(&["plain"], 32, Some("plain.png"))]
    #[case::not_found(&["missing"], 32, None)]
    fn test_find_themed_icon_path(
        icon_themes: TempDirectory,
        #[case] names: &[&str],
        #[case] size: u16,
        #[case] expected: Option<&str>,
    ) {
        let icons = icon_themes.join("icons");
        let base_directories = std::slice::from_ref(&icons);
        let themes = Theme::load_with_parents("child", base_directories);

        assert_eq!(
            find_themed_icon_path(names, size, &themes, base_directories),
            expected.map(|path| icons.join(path))
        );
    }

    #[test]
    fn test_desktop_file_with_absolute_icon_path() {
        let mut image = Vec::new();

        image::RgbaImage::new(8, 8)
            .write_to(
                &mut std::io::Cursor::new(&mut image),
                image::ImageFormat::Png,
            )
            .expect("encode image");

        let mut builder = TempDirectoryBuilder::default();

        builder.add_binary_file("icon.png", &image);
        builder.add_text_file_with("app.desktop", |root| {
            format!(
                "[Desktop Entry]\nName=App\nIcon={}\n",
                root.join("icon.png").display()
            )
        });

        let directory = builder.build().expect("create directory");
        let icon = get_file_icon(directory.join("app.desktop"), 16).expect("icon");

        assert_eq!((icon.width, icon.height), (16, 16));
    }

    fn assert_theme_cache_reused(
        icon_themes: &TempDirectory,
        change: impl FnOnce(&Path) -> (&'static str, Vec<PathBuf>),
        expected: bool,
    ) {
        let icons = icon_themes.join("icons");
        let cache = ThemeCache::new();
        let first = cache.load("child", std::slice::from_ref(&icons));
        let (theme_name, base_directories) = change(&icons);
        let second = cache.load(theme_name, &base_directories);

        assert_eq!(std::sync::Arc::ptr_eq(&first, &second), expected);
    }

    #[rstest]
    fn test_theme_cache_reused_when_unchanged(icon_themes: TempDirectory) {
        assert_theme_cache_reused(
            &icon_themes,
            |icons| ("child", vec![icons.to_owned()]),
            true,
        );
    }

    #[rstest]
    fn test_theme_cache_reloaded_for_other_theme(icon_themes: TempDirectory) {
        assert_theme_cache_reused(
            &icon_themes,
            |icons| ("parent", vec![icons.to_owned()]),
            false,
        );
    }

    #[rstest]
    fn test_theme_cache_reloaded_for_other_base_directories(icon_themes: TempDirectory) {
        assert_theme_cache_reused(
            &icon_themes,
            |icons| ("child", vec![icons.to_owned(), icons.join("extra")]),
            false,
        );
    }

    #[rstest]
    fn test_theme_cache_reloaded_when_theme_installed(icon_themes: TempDirectory) {
        assert_theme_cache_reused(
            &icon_themes,
            |icons| {
                fs::create_dir(icons.join("new-theme")).expect("create theme directory");
                ("child", vec![icons.to_owned()])
            },
            false,
        );
    }

    #[rstest]
    fn test_theme_cache_reloaded_when_index_theme_changed(icon_themes: TempDirectory) {
        assert_theme_cache_reused(
            &icon_themes,
            |icons| {
                fs::File::options()
                    .write(true)
                    .open(icons.join("child/index.theme"))
                    .expect("open index.theme")
                    .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
                    .expect("set modification time");
                ("child", vec![icons.to_owned()])
            },
            false,
        );
    }

    #[rstest]
    #[case::png("myapp.png", "myapp")]
    #[case::svg("myapp.svg", "myapp")]
    #[case::xpm("myapp.xpm", "myapp")]
    #[case::no_extension("myapp", "myapp")]
    #[case::dotted_name("org.gnome.Nautilus", "org.gnome.Nautilus")]
    #[case::dotted_name_with_extension("org.gnome.Nautilus.png", "org.gnome.Nautilus")]
    #[case::extension_without_dot("myapppng", "myapppng")]
    fn test_strip_image_extension(#[case] icon_name: &str, #[case] expected: &str) {
        assert_eq!(strip_image_extension(icon_name), expected);
    }
}
