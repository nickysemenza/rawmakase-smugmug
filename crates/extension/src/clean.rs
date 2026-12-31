//! The client the rest of the extension gets: no secret leaves it in an error,
//! and none reaches the record or a file in a page's address.
use crate::redact::Redactor;
use contract::{Album, Child, ChildKind, FoundImage, Held, RemoteImage, Saved, SmugError, SmugMug};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) struct CleanClient {
    inner: Arc<dyn SmugMug>,
    redactor: Arc<Redactor>,
}

impl CleanClient {
    pub(crate) fn new(inner: Arc<dyn SmugMug>, redactor: Arc<Redactor>) -> Self {
        Self { inner, redactor }
    }

    fn map<T>(&self, result: Result<T, SmugError>) -> Result<T, SmugError> {
        result.map_err(|e| self.redactor.smug_error(e))
    }

    fn album(&self, mut album: Album) -> Album {
        album.url = self.redactor.url(&album.url).unwrap_or_default();
        album
    }

    fn image(&self, mut image: RemoteImage) -> RemoteImage {
        image.url = image.url.and_then(|url| self.redactor.url(&url));
        image
    }

    fn found(&self, found: Vec<FoundImage>) -> Vec<FoundImage> {
        let clean = |f: FoundImage| FoundImage {
            image: self.image(f.image),
            ..f
        };
        found.into_iter().map(clean).collect()
    }

    fn child(&self, mut child: Child) -> Child {
        if let ChildKind::Gallery { album, privacy } = child.what {
            let album = self.album(album);
            child.what = ChildKind::Gallery { album, privacy };
        }
        child
    }
}

impl SmugMug for CleanClient {
    fn whoami(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        self.map(self.inner.whoami(stop))
    }

    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError> {
        let albums = self.map(self.inner.albums(stop))?;
        Ok(albums.into_iter().map(|a| self.album(a)).collect())
    }

    fn top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        self.map(self.inner.top_folder(stop))
    }

    fn children(&self, node: &str, stop: &AtomicBool) -> Result<Vec<Child>, SmugError> {
        let children = self.map(self.inner.children(node, stop))?;
        Ok(children.into_iter().map(|c| self.child(c)).collect())
    }

    fn create_gallery(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError> {
        self.map(self.inner.create_gallery(parent, name, stop))
            .map(|a| self.album(a))
    }

    fn create_folder(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError> {
        self.map(self.inner.create_folder(parent, name, stop))
    }

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.map(self.inner.upload(album, file, stop))
            .map(|i| self.image(i))
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.map(self.inner.replace(image, file, stop))
            .map(|i| self.image(i))
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        self.map(self.inner.save_original(image, folder, stop))
    }

    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError> {
        self.map(self.inner.held(image, stop))
    }

    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError> {
        self.map(self.inner.album_images(album, stop))
            .map(|f| self.found(f))
    }

    fn find(
        &self,
        album: &str,
        md5: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        self.map(self.inner.find(album, md5, stop))
            .map(|f| self.found(f))
    }
}
