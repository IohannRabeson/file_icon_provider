use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Mutex, PoisonError},
};

use crate::Icon;
use log::error;

fn ensure_gtk_initialized() -> bool {
    static INIT_LOCK: Mutex<()> = Mutex::new(());

    if gtk::is_initialized_main_thread() {
        return true;
    }

    let _guard = INIT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);

    if gtk::is_initialized() {
        error!(
            "GTK was initialized on another thread: icons must be requested from the thread that initialized GTK"
        );
        return false;
    }

    if let Err(error) = gtk::init() {
        error!("Failed to initialize GTK: {error}");
        return false;
    }

    true
}

pub(crate) fn get_file_icon(path: impl AsRef<Path>, size: u16) -> Option<Icon> {
    use gio::{
        Cancellable, File, FileQueryInfoFlags,
        prelude::{Cast, FileExt},
    };
    use gtk::{IconLookupFlags, IconTheme, prelude::IconThemeExt};

    if !ensure_gtk_initialized() {
        return None;
    }

    let file = File::for_path(path);
    let file_info = match file.query_info("*", FileQueryInfoFlags::NONE, None::<&Cancellable>) {
        Ok(file_info) => file_info,
        Err(error) => {
            error!("Can't get file info: {error}");
            return None;
        }
    };
    let Some(content_type) = file_info.content_type() else {
        error!("Unable to get file content type");
        return None;
    };
    let icon = gio::functions::content_type_get_icon(&content_type);
    let Some(icon) = icon.dynamic_cast_ref::<gio::ThemedIcon>() else {
        error!("Failed to cast icon into gio::ThemedIcon");
        return None;
    };
    let Some(icon_theme) = IconTheme::default() else {
        error!("Failed to create icon theme");
        return None;
    };

    for name in icon.names() {
        if let Some(pixbuf) = icon_theme
            .load_icon(&name, i32::from(size), IconLookupFlags::empty())
            .ok()
            .flatten()
        && let Ok(width) = u32::try_from(pixbuf.width())
        && let Ok(height) = u32::try_from(pixbuf.height())
        {
            return Some(Icon {
                width,
                height,
                pixels: pixbuf.read_pixel_bytes().to_vec(),
            });
        }
    }

    None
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
