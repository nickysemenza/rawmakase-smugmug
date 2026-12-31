//! Delete after upload: only what SmugMug confirmed goes from the folder.
use super::*;

const TRIP: &str = "/api/v2/album/TRIP";

fn harness() -> Harness {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: TRIP.into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h
}

fn add(delete: bool) -> Value {
    json!({"action": "Add to gallery", "gallery": "Trip", "delete-local": delete})
}

/// Writes and hands over one file per name, each its own photo.
fn hand_over(h: &Harness, options: Value, names: &[&str]) {
    let folder = h.export_dir.path();
    let count = names.len() as u32;
    let begin = begin_req("d", folder, count, options);
    h.host.request(begin).unwrap();
    for (index, name) in names.iter().enumerate() {
        let path = folder.join(name);
        std::fs::write(&path, name).unwrap();
        let file = file_req("d", index as u32, &path, Some(&format!("photo-{name}")));
        h.host.request(file).unwrap();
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
    let h = harness();
    std::fs::write(h.export_dir.path().join("mine.jpg"), "mine").unwrap();
    h.smug.on_upload(
        |_, path, _| match path.file_name().unwrap().to_str().unwrap() {
            "refused.jpg" => Err(SmugError::Refused("no".into())),
            "unclear.jpg" => Err(SmugError::Uncertain("lost".into())),
            _ => uploaded(path),
        },
    );
    let names = ["sent.jpg", "refused.jpg", "unclear.jpg", "raw.tif"];
    hand_over(&h, add(true), &names);
    let ended = end(&h, 4, false);
    assert_eq!(
        left(&h),
        ["mine.jpg", "raw.tif", "refused.jpg", "unclear.jpg"]
    );
    assert!(!ended.message.unwrap().contains("deleted"));
}

#[test]
fn nothing_is_deleted_unless_asked() {
    let h = harness();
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
    let h = harness();
    let update = json!({"action": "Update published", "delete-local": true});
    hand_over(&h, update, &["a.jpg"]);
    let ended = end(&h, 1, false);
    assert_eq!(ended.files[0].result, Sent::Skipped);
    assert_eq!(left(&h), ["a.jpg"]);
}

/// Neither a file written again nor one put in its place is the export's.
#[test]
fn a_file_changed_since_the_export_stays() {
    let h = harness();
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
    let h = harness();
    for (n, key) in ["ONE", "TWO"].iter().enumerate() {
        let album = Album {
            uri: format!("/api/v2/album/{key}"),
            name: (*key).into(),
            url: String::new(),
        };
        h.smug.set_albums(vec![album]);
        let image = format!("/api/v2/image/{n}");
        h.smug.on_upload(move |_, _, _| {
            Ok(RemoteImage {
                uri: image.clone(),
                url: None,
            })
        });
        let to = json!({"action": "Add to gallery", "gallery": key});
        hand_over(&h, to, &["a.jpg"]);
        end(&h, 1, false);
    }
    let update = json!({"action": "Update published", "delete-local": true});
    h.smug.on_replace(|image, _, _| match image {
        "/api/v2/image/1" => Err(SmugError::Refused("no".into())),
        _ => Ok(RemoteImage {
            uri: image.into(),
            url: None,
        }),
    });
    hand_over(&h, update.clone(), &["a.jpg"]);
    assert_eq!(end(&h, 1, false).files[0].result, Sent::Failed);
    assert_eq!(left(&h), ["a.jpg"]);

    h.smug.on_replace(|image, _, _| {
        Ok(RemoteImage {
            uri: image.into(),
            url: None,
        })
    });
    hand_over(&h, update, &["a.jpg"]);
    end(&h, 1, false);
    assert!(left(&h).is_empty());
}
