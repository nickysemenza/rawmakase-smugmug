//! Delete after upload: only what SmugMug confirmed goes from the folder.
use super::*;

fn add(delete: bool) -> Value {
    json!({"action": "Add to gallery", "gallery": "Trip", "delete-local": delete})
}

/// Writes and hands over one file per name, each its own photo.
fn hand_over(h: &Harness, options: Value, names: &[&str]) {
    let folder = h.export_dir.path();
    h.host
        .request(begin_req("d", folder, names.len() as u32, options))
        .unwrap();
    for (index, name) in names.iter().enumerate() {
        let path = h.write_export(name);
        h.host
            .request(file_req(
                "d",
                index as u32,
                &path,
                Some(&format!("photo-{name}")),
            ))
            .unwrap();
    }
}

fn end(h: &Harness, files: u32, cancelled: bool) -> ExportEnded {
    let ended = h.host.request(end_req("d", files, cancelled)).unwrap();
    serde_json::from_value(ended).unwrap()
}

fn left(h: &Harness) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(h.export_dir.path())
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn uploaded(path: &Path) -> Result<RemoteImage, SmugError> {
    let name = path.file_stem().unwrap().to_string_lossy();
    Ok(RemoteImage {
        uri: format!("/api/v2/image/{name}"),
        url: None,
    })
}

#[test]
fn only_confirmed_files_are_deleted() {
    let h = Harness::with_trip();
    h.write_export("mine.jpg");
    h.smug.on_upload(
        |_, path, _| match path.file_name().unwrap().to_str().unwrap() {
            "refused.jpg" => Err(SmugError::Refused("no".into())),
            "unclear.jpg" => Err(SmugError::Uncertain("lost".into())),
            _ => uploaded(path),
        },
    );
    hand_over(
        &h,
        add(true),
        &["sent.jpg", "refused.jpg", "unclear.jpg", "raw.tif"],
    );
    let ended = end(&h, 4, false);
    assert_eq!(
        left(&h),
        ["mine.jpg", "raw.tif", "refused.jpg", "unclear.jpg"]
    );
    assert!(!ended.message.unwrap().contains("deleted"));
}

#[test]
fn nothing_is_deleted_unless_asked() {
    let h = Harness::with_trip();
    let mut unset = add(false);
    unset.as_object_mut().unwrap().remove("delete-local");
    hand_over(&h, unset, &["a.jpg"]);
    end(&h, 1, false);
    hand_over(&h, add(false), &["b.jpg"]);
    end(&h, 1, false);
    assert_eq!(left(&h), ["a.jpg", "b.jpg"]);
}

#[test]
fn skipped_photos_keep_their_files() {
    let h = Harness::with_trip();
    let update = json!({"action": "Update published", "delete-local": true});
    hand_over(&h, update, &["a.jpg"]);
    let ended = end(&h, 1, false);
    assert_eq!(ended.files[0].result, Sent::Skipped);
    assert_eq!(left(&h), ["a.jpg"]);
}

/// Neither a file written again nor one put in its place is the export's.
#[test]
fn a_file_changed_since_the_export_stays() {
    let h = Harness::with_trip();
    let folder = h.export_dir.path().to_path_buf();
    h.smug.on_upload(move |_, path, _| {
        let name = path.file_name().unwrap();
        if name == "again.jpg" {
            std::fs::write(folder.join(name), "another export").unwrap();
        }
        if name == "link.jpg" {
            std::fs::remove_file(folder.join(name)).unwrap();
            std::os::unix::fs::symlink(folder.join("target"), folder.join(name)).unwrap();
        }
        uploaded(path)
    });
    hand_over(&h, add(true), &["again.jpg", "link.jpg", "same.jpg"]);
    let ended = end(&h, 3, false);
    assert_eq!(left(&h), ["again.jpg", "link.jpg"]);
    assert_eq!(
        ended.message.as_deref(),
        Some("Uploaded to Trip. 2 exported files weren't deleted (again.jpg: it changed since)")
    );
}

/// The photo stays on disk while any of its galleries still lacks it.
#[test]
fn a_photo_sent_to_only_some_galleries_keeps_its_file() {
    let h = Harness::with_trip();
    for (n, key) in ["ONE", "TWO"].iter().enumerate() {
        h.smug.set_albums(vec![Album {
            uri: format!("/api/v2/album/{key}"),
            name: (*key).into(),
            url: String::new(),
        }]);
        let img = format!("/api/v2/image/{n}");
        h.smug.on_upload(move |_, _, _| {
            Ok(RemoteImage {
                uri: img.clone(),
                url: None,
            })
        });
        hand_over(&h, add_to(key), &["a.jpg"]);
        end(&h, 1, false);
    }
    let update = json!({"action": "Update published", "delete-local": true});
    h.smug.on_replace(|img, _, _| match img {
        "/api/v2/image/1" => Err(SmugError::Refused("no".into())),
        _ => Ok(RemoteImage {
            uri: img.into(),
            url: None,
        }),
    });
    hand_over(&h, update.clone(), &["a.jpg"]);
    assert_eq!(end(&h, 1, false).files[0].result, Sent::Failed);
    assert_eq!(left(&h), ["a.jpg"]);

    h.smug.on_replace(|img, _, _| {
        Ok(RemoteImage {
            uri: img.into(),
            url: None,
        })
    });
    hand_over(&h, update, &["a.jpg"]);
    end(&h, 1, false);
    assert!(left(&h).is_empty());
}
