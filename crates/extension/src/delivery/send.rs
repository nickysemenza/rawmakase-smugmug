//! Uploading new photos and replacing published copies on SmugMug.
use super::Action;
use super::gate::Effect;
use super::queue::{FileOutcome, Shared, Stop, StopKind};
use super::sync::{Galleries, Job};
use crate::collections;
use crate::snapshot::{self, Snapshot};
use contract::{Album, FoundImage, PublishedCopy, RemoteImage, SmugError};
use rawmakase_extension::protocol::method::Sent;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::atomic::Ordering;

impl Shared {
    pub(super) fn send_file(&self, photo_uuid: &str, file: &Path) -> Result<FileOutcome, Stop> {
        let _process = self
            .process_lock
            .acquire(&self.data_dir)
            .map_err(Stop::failed)?;
        let _photo = self
            .photo_locks
            .acquire(photo_uuid, &self.stop)
            .ok_or(SmugError::Cancelled)?;

        // Pending sends come first, so no later failure can hide one.
        self.nothing_pending(photo_uuid, &[])?;
        let mut copies = self.ledger.copies_of(photo_uuid).map_err(Stop::unread)?;
        self.nothing_pending(photo_uuid, &copies)?;

        let gallery = match &self.action {
            Action::Sync(sync) => return self.sync(sync, photo_uuid, copies, file),
            Action::UpdatePublished if copies.is_empty() => {
                return Ok(FileOutcome::skipped("not published yet"));
            }
            Action::UpdatePublished => None,
            Action::AddToGallery(album) => {
                copies.retain(|c| c.album == album.uri);
                Some(album)
            }
        };
        let file = self.snapshot(file)?;
        match gallery {
            Some(album) if copies.is_empty() => Ok(FileOutcome {
                remote: Some(self.upload(photo_uuid, album, None, &file)?),
                ..FileOutcome::new(Sent::Sent, None)
            }),
            _ => {
                let jobs = copies.into_iter().map(Job::Replace).collect();
                self.send_all(photo_uuid, jobs, gallery, &file)
            }
        }
    }

    pub(super) fn snapshot(&self, file: &Path) -> Result<Snapshot, Stop> {
        Snapshot::take(&self.data_dir.join(snapshot::FOLDER), file)
            .map_err(|e| Stop::failed(format!("couldn't copy the exported file: {e}")))
    }

    /// Uploads a photo to its collection's gallery.
    fn publish(
        &self,
        sync: &Galleries,
        photo_uuid: &str,
        collection: i64,
        file: &Snapshot,
    ) -> Result<RemoteImage, Stop> {
        let album = self.gallery_of(sync, photo_uuid, collection)?;
        self.upload(photo_uuid, &album, Some(collection), file)
    }

    /// Without this the photo only stays listed as edited, so a failure here
    /// isn't the send's.
    fn note(&self, photo_uuid: &str, image: &str) {
        if !self.older.load(Ordering::Relaxed) {
            let _ = self.ledger.note_exported(photo_uuid, image, self.began);
        }
    }

    fn upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        collection: Option<i64>,
        file: &Snapshot,
    ) -> Result<RemoteImage, Stop> {
        let listed = self.check_gallery(photo_uuid, album, file, None)?;
        let shown = Album {
            name: self.redactor.text(&album.name),
            ..album.clone()
        };
        let mut claimed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let gate = self.gate(photo_uuid, Effect::Upload { album, collection })?;
            let claim = self.ledger.begin_upload(
                photo_uuid,
                &shown,
                &file.name,
                &file.md5,
                listed,
                &self.member,
                gate.as_ref(),
            );
            match claim {
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                claim => {
                    claimed = Some(self.claimed(claim, photo_uuid, &album.name)?);
                    break;
                }
            }
        }
        let sending = claimed.ok_or_else(|| Stop::failed(collections::OTHER_CATALOG))?;
        self.orders.remember_upload(sending.id, self.order);
        let reply = self.client.upload(&album.uri, &file.path, &self.stop);
        let remote = self.settle(&sending, reply)?;
        self.orders.finish_upload(sending.id, &remote.uri);
        self.note(photo_uuid, &remote.uri);
        Ok(remote)
    }

    /// Refuses bytes the gallery already holds, whoever's they are (except
    /// another recorded image of the same photo when replacing). Otherwise
    /// answers the ledger's mark from before the gallery was listed.
    fn check_gallery(
        &self,
        photo_uuid: &str,
        album: &Album,
        file: &Snapshot,
        replacing: Option<&str>,
    ) -> Result<i64, Stop> {
        let mut listings = self.lock_of(&self.listings);
        let (mark, images) = match listings.entry(album.uri.clone()) {
            Entry::Occupied(listed) => listed.into_mut(),
            Entry::Vacant(new) => {
                let mark = self.ledger.mark().map_err(Stop::unread)?;
                new.insert((mark, self.client.album_images(&album.uri, &self.stop)?))
            }
        };
        for there in images
            .iter()
            .filter(|i| replacing != Some(i.image.uri.as_str()))
        {
            if !there.md5.eq_ignore_ascii_case(&file.md5) {
                continue;
            }
            let image = &there.image;
            let owner = self
                .ledger
                .copy_of_image(&image.uri)
                .map_err(Stop::unread)?;
            if replacing.is_some()
                && owner
                    .as_ref()
                    .is_some_and(|copy| copy.photo_uuid == photo_uuid)
            {
                continue;
            }
            return Err(already_there(
                photo_uuid,
                owner.as_ref(),
                image,
                &album.name,
            ));
        }
        // One that can't be compared yet might be this very file.
        if images
            .iter()
            .any(|i| replacing != Some(i.image.uri.as_str()) && (i.processing || i.md5.is_empty()))
        {
            return Err(Stop::failed(format!(
                "SmugMug hasn't finished processing a photo in {}, which could be this one; nothing was sent, export again later",
                album.name
            )));
        }
        if replacing.is_none() && matches!(self.action, Action::Sync(_)) {
            self.not_known_by_name(images, album, &file.name)?;
        }
        Ok(*mark)
    }

    /// A photo published some other way comes back as different bytes when it is
    /// exported here, but mostly under the same name.
    fn not_known_by_name(
        &self,
        images: &[FoundImage],
        album: &Album,
        file: &str,
    ) -> Result<(), Stop> {
        let stem = |name: &str| {
            let stem = Path::new(name).file_stem().unwrap_or_default();
            stem.to_string_lossy().to_lowercase()
        };
        for there in images.iter().filter(|i| stem(&i.name) == stem(file)) {
            let image = &there.image;
            let owner = self.ledger.copy_of_image(&image.uri);
            if owner.map_err(Stop::unread)?.is_none() {
                let page = image.url.as_deref().unwrap_or(&image.uri);
                return Err(Stop::failed(format!(
                    "not uploaded, {} already has a {} that this plugin doesn't know, which may be this photo: {page}. If it isn't, use Add to gallery",
                    album.name, there.name
                )));
            }
        }
        Ok(())
    }

    /// Does a photo's jobs one by one. Another is tried after an ordinary
    /// failure only.
    pub(super) fn send_all(
        &self,
        photo_uuid: &str,
        jobs: Vec<Job>,
        gallery: Option<&Album>,
        file: &Snapshot,
    ) -> Result<FileOutcome, Stop> {
        let total = jobs.len();
        let mut updated = 0;
        let mut remote = None;
        let mut stopped: Option<Stop> = None;
        let mut copies = Vec::new();
        for job in jobs {
            let sent = match (&job, &self.action) {
                (Job::Publish(collection), Action::Sync(sync)) => {
                    self.publish(sync, photo_uuid, *collection, file).map(Some)
                }
                (Job::Publish(_), _) => continue,
                (Job::Replace(copy), _) => {
                    copies.push(copy.clone());
                    self.replace(copy, gallery, file)
                }
            };
            match sent {
                Ok(sent) => {
                    updated += 1;
                    remote = sent.or(remote);
                }
                Err(stop) if stop.kind == StopKind::Failed => {
                    stopped.get_or_insert(stop);
                }
                Err(stop) => {
                    stopped = Some(stop);
                    break;
                }
            }
        }
        // Another send may have been left pending meanwhile.
        if stopped.is_none() {
            stopped = self.nothing_pending(photo_uuid, &copies).err();
        }
        let Some(mut stop) = stopped else {
            let message = remote.is_none().then(|| "already up to date".into());
            return Ok(FileOutcome {
                remote: remote.filter(|_| total == 1),
                ..FileOutcome::new(Sent::Sent, message)
            });
        };
        if updated > 0 && stop.kind == StopKind::Cancelled {
            stop.kind = StopKind::Failed;
        }
        if updated > 0 || total > 1 {
            stop.updated = Some((updated, total));
        }
        Err(stop)
    }

    /// Replaces the image, or answers `None` if it already holds the file. What
    /// SmugMug held isn't kept: the photo itself is in the catalog.
    fn replace(
        &self,
        copy: &PublishedCopy,
        gallery: Option<&Album>,
        file: &Snapshot,
    ) -> Result<Option<RemoteImage>, Stop> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled.into());
        }
        const PROCESSING: &str =
            "SmugMug is processing this photo; nothing was sent, try again later";
        let held = self.client.held(&copy.image, &self.stop)?;
        if held.processing {
            return Err(Stop::failed(PROCESSING));
        }
        if held.md5.eq_ignore_ascii_case(&file.md5) {
            self.check_order(&copy.image)?;
            self.record_order(&copy.image);
            self.note(&copy.photo_uuid, &copy.image);
            return Ok(None);
        }
        if let Action::AddToGallery(album) = &self.action {
            self.check_gallery(&copy.photo_uuid, album, file, Some(&copy.image))?;
        }
        let gallery = gallery.map(|album| self.redactor.text(&album.name));
        let shown = gallery.as_deref().unwrap_or("the same gallery");
        let mut claimed = None;
        for attempt in 0..collections::MAX_STALE_RETRIES {
            let gate = self.gate(&copy.photo_uuid, Effect::Replace { image: &copy.image })?;
            let claim = self.ledger.begin_replacement(
                &copy.photo_uuid,
                &copy.image,
                gallery.as_deref(),
                &held.md5,
                &file.name,
                &file.md5,
                &self.member,
                gate.as_ref(),
            );
            match claim {
                Err(e)
                    if collections::is_retryable(&e)
                        && attempt + 1 < collections::MAX_STALE_RETRIES =>
                {
                    collections::stale_backoff(attempt);
                    continue;
                }
                claim => {
                    claimed = Some(self.claimed(claim, &copy.photo_uuid, shown)?);
                    break;
                }
            }
        }
        let sending = claimed.ok_or_else(|| Stop::failed(collections::OTHER_CATALOG))?;
        let reply = self.client.replace(&copy.image, &file.path, &self.stop);
        if matches!(reply, Ok(_) | Err(SmugError::Uncertain(_))) {
            self.record_order(&copy.image);
        }
        let remote = self.settle(&sending, reply)?;
        self.note(&copy.photo_uuid, &copy.image);
        Ok(Some(remote))
    }
}

pub(super) fn already_there(
    photo_uuid: &str,
    owner: Option<&PublishedCopy>,
    image: &RemoteImage,
    gallery: &str,
) -> Stop {
    let owner = match owner {
        Some(copy) if copy.photo_uuid == photo_uuid => "recorded for this photo",
        Some(_) => "recorded for another photo",
        None => "not recorded for any photo",
    };
    let page = image.url.as_deref().unwrap_or(&image.uri);
    Stop::failed(format!(
        "not sent, the same file is already in the gallery, {owner}: {page} in {gallery}"
    ))
}
