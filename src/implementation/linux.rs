use std::{
    cell::RefCell, collections::BTreeMap, ffi::OsStr, os::unix::fs::PermissionsExt, path::Path,
};

use crate::Icon;
use log::error;

fn icon_theme_name() -> Option<String> {
    use gio::{Settings, SettingsBackend, SettingsSchemaSource, prelude::SettingsExt};

    let schema = SettingsSchemaSource::default()?.lookup("org.gnome.desktop.interface", true)?;

    Some(
        Settings::new_full(&schema, None::<&SettingsBackend>, None)
            .string("icon-theme")
            .into(),
    )
}

fn load_icon(icon_path: &Path, size: u16) -> Option<Icon> {
    use gdk_pixbuf::Pixbuf;

    let pixbuf = match Pixbuf::from_file_at_size(icon_path, i32::from(size), i32::from(size)) {
        Ok(pixbuf) => pixbuf,
        Err(error) => {
            error!("Failed to load icon {}: {error}", icon_path.display());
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
        .flat_map(|row| &row[..row_length])
        .copied()
        .collect();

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
    let theme = icon_theme_name().unwrap_or_else(|| String::from("hicolor"));

    icon.names().iter().find_map(|name| {
        freedesktop_icons::lookup(name)
            .with_size(size)
            .with_theme(&theme)
            .with_cache()
            .find()
            .and_then(|icon_path| load_icon(&icon_path, size))
    })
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
    use super::{Provider, get_file_icon};
    use rstest::rstest;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, path::PathBuf, rc::Rc};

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
}
