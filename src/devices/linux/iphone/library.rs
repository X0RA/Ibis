//! Read only library metadata via shared iphone_db; never open image, video, or thumbnail files.
use crate::devices::{Metadata, Visibility, iphone_db::IphoneIndex};
use gio::{Cancellable, File, prelude::*};
use std::error::Error;

pub struct Library {
    root: File,
    index: IphoneIndex,
}

impl Library {
    pub fn read(dcim: &File, cancel: &Cancellable) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if !dcim.uri().starts_with("afc://") {
            return Err(
                "iPhone privacy metadata requires gvfs-afc. No media has been displayed.".into(),
            );
        }
        let root = dcim.parent().ok_or("Cannot locate the iPhone library")?;
        let database = root.child("PhotoData/Photos.sqlite");
        let path = database.path().ok_or(
            "Cannot access the mounted iPhone database. Make sure GVfs FUSE is available.",
        )?;
        let cancel_flag = cancel.clone();
        let index = IphoneIndex::read_sqlite(&path, move || cancel_flag.is_cancelled())?;
        Ok(Self { root, index })
    }

    fn relative(&self, file: &File) -> Option<String> {
        let root = self.root.uri();
        file.uri()
            .strip_prefix(root.as_str())
            .and_then(|path| gio::glib::uri_unescape_string(path, Some("/")))
            .map(|path| path.to_string())
    }

    pub fn visibility(&self, file: &File) -> Visibility {
        self.relative(file)
            .map(|path| self.index.visibility(&path))
            .unwrap_or(Visibility::Unknown)
    }

    pub fn metadata(&self, file: &File) -> Metadata {
        self.relative(file)
            .map(|path| self.index.metadata(&path))
            .unwrap_or_default()
    }
}
