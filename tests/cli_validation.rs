//! Exercise the administrative CLI against a real temporary SQLite database.
//! No Kodi service or external network access is required.
use std::process::{Command, Output};
use tempfile::tempdir;

fn cli(db: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dede-tv-core"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .expect("CLI binary should launch")
}

#[test]
fn rejected_virtual_names_never_modify_channel_list_or_resume_selection() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");

    let added = cli(&db, &["add", "News", "news.mp4", "1000"]);
    assert!(added.status.success(), "{added:?}");
    let selected = cli(&db, &["select", "virtual:News"]);
    assert!(selected.status.success(), "{selected:?}");

    let too_long = "é".repeat(47);
    for invalid in ["pvr:1", "virtual:News", "bad\nname", too_long.as_str()] {
        let result = cli(&db, &["add", invalid, "clip.mp4", "1000"]);
        assert!(
            !result.status.success(),
            "invalid name accepted: {invalid:?}"
        );
    }

    let listed = cli(&db, &["list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(String::from_utf8(listed.stdout).unwrap(), "News\n");

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(String::from_utf8(last.stdout).unwrap(), "virtual:News\n");
}

#[test]
fn selection_rejects_missing_or_unresumable_channels_without_changing_last() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["add", "News", "news.mp4", "1000"])
        .status
        .success());
    assert!(cli(&db, &["select", "News"]).status.success());

    for invalid in [
        "Missing",
        "virtual:Missing",
        "virtual:bad\nname",
        "pvr:0",
        "pvr:-1",
        "pvr:+1",
        "pvr:4294967296",
        "pvr:not-a-number",
    ] {
        let result = cli(&db, &["select", invalid]);
        assert!(
            !result.status.success(),
            "invalid selection accepted: {invalid:?}"
        );
    }
    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(String::from_utf8(last.stdout).unwrap(), "virtual:News\n");
}

#[test]
fn request_virtual_rejects_invalid_names_before_generating_kodi_json() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["add", "News", "news.mp4", "1000"])
        .status
        .success());

    for invalid in ["pvr:1", "virtual:News", "bad\nname"] {
        let output = cli(
            &db,
            &["request-virtual", invalid, dir.path().to_str().unwrap()],
        );
        assert!(
            !output.status.success(),
            "invalid preview accepted: {invalid:?}"
        );
        assert!(
            output.stdout.is_empty(),
            "invalid preview emitted Kodi JSON"
        );
    }

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert!(last.stdout.is_empty() || last.stdout == b"\n");
}

#[test]
fn invalid_video_durations_never_replace_an_existing_channel() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["add", "News", "original.mp4", "1000"])
        .status
        .success());
    assert!(cli(&db, &["select", "virtual:News"]).status.success());

    for duration in ["0", "-1", "+1", "not-a-number", "18446744073709551616"] {
        let result = cli(&db, &["add", "News", "replacement.mp4", duration]);
        assert!(
            !result.status.success(),
            "invalid duration accepted: {duration:?}"
        );
        assert!(
            result.stdout.is_empty(),
            "failed add printed success output"
        );
    }

    let listed = cli(&db, &["list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(listed.stdout, b"News\n");

    let current = cli(&db, &["now", "News"]);
    assert!(current.status.success(), "{current:?}");
    assert!(
        String::from_utf8_lossy(&current.stdout).starts_with("original.mp4 @ "),
        "invalid add replaced the existing playlist: {current:?}"
    );

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(last.stdout, b"virtual:News\n");
}

#[test]
fn request_pvr_rejects_invalid_ids_without_emitting_kodi_json_or_changing_selection() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["select", "pvr:7"]).status.success());

    for invalid in ["0", "-1", "+1", "abc", "4294967296"] {
        let output = cli(&db, &["request-pvr", invalid]);
        assert!(
            !output.status.success(),
            "invalid PVR ID accepted: {invalid:?}"
        );
        assert!(output.stdout.is_empty(), "invalid PVR ID emitted Kodi JSON");
    }

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(last.stdout, b"pvr:7\n");
}

#[test]
fn resume_without_saved_channel_does_not_contact_kodi() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");

    // On first boot there is no selected channel and Kodi may not be running.
    // This path must complete without attempting a playback connection.
    let output = cli(&db, &["resume-last", dir.path().to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"No last channel stored\n");

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(last.stdout, b"\n");
}

#[test]
fn bare_and_prefixed_virtual_selection_persist_the_same_resume_identity() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["add", "News", "news.mp4", "1000"])
        .status
        .success());
    for selection in ["News", "virtual:News"] {
        let selected = cli(&db, &["select", selection]);
        assert!(selected.status.success(), "{selected:?}");
        let last = cli(&db, &["last"]);
        assert!(last.status.success(), "{last:?}");
        assert_eq!(last.stdout, b"virtual:News\n");
    }
}

#[test]
fn request_pvr_canonicalizes_leading_zeros_without_changing_saved_selection() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    assert!(cli(&db, &["select", "pvr:7"]).status.success());

    // Previewing a channel must neither persist it nor send anything to Kodi.
    let preview = cli(&db, &["request-pvr", "00012"]);
    assert!(preview.status.success(), "{preview:?}");
    let json = String::from_utf8(preview.stdout).unwrap();
    assert!(json.contains("\"method\":\"Player.Open\""), "{json}");
    assert!(json.contains("\"channelid\":12"), "{json}");
    assert!(!json.contains("\"channelid\":00012"), "{json}");

    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(last.stdout, b"pvr:7\n");
}

#[test]
fn maximum_pvr_channel_id_is_accepted_and_persisted_canonically() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");

    // u32::MAX is a valid Kodi PVR channel ID; one greater is rejected.
    let preview = cli(&db, &["request-pvr", "4294967295"]);
    assert!(preview.status.success(), "{preview:?}");
    let json = String::from_utf8(preview.stdout).unwrap();
    assert!(json.contains("\"channelid\":4294967295"), "{json}");

    // A leading-zero preview must also serialize as a numeric Kodi channel ID.
    let padded_preview = cli(&db, &["request-pvr", "04294967295"]);
    assert!(padded_preview.status.success(), "{padded_preview:?}");
    let padded_json = String::from_utf8(padded_preview.stdout).unwrap();
    assert!(
        padded_json.contains("\"channelid\":4294967295"),
        "{padded_json}"
    );
    assert!(
        !padded_json.contains("\"channelid\":04294967295"),
        "{padded_json}"
    );

    let selected = cli(&db, &["select", "pvr:04294967295"]);
    assert!(selected.status.success(), "{selected:?}");
    let last = cli(&db, &["last"]);
    assert!(last.status.success(), "{last:?}");
    assert_eq!(last.stdout, b"pvr:4294967295\n");

    let rejected = cli(&db, &["select", "pvr:4294967296"]);
    assert!(!rejected.status.success(), "{rejected:?}");
    let last = cli(&db, &["last"]);
    assert_eq!(last.stdout, b"pvr:4294967295\n");
}

#[test]
fn ad_breaks_cli_and_segment_report() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("channels.sqlite");
    let media = dir.path().join("media");
    std::fs::create_dir_all(media.join(".spots")).unwrap();
    let film = media.join("film.mkv");
    let spot = media.join(".spots/spot.mp4");
    std::fs::write(&film, [7u8; 4096]).unwrap();
    std::fs::write(&spot, [7u8; 4096]).unwrap();
    let added = cli(&db, &["add", "Kino", film.to_str().unwrap(), "3600000"]);
    assert!(added.status.success(), "{added:?}");
    let plan = format!(
        r#"{{"interval_ms":600000,"spots":[{{"path":"{}","duration_ms":20000,"weight":4}}]}}"#,
        spot.display()
    );
    let set = cli(&db, &["ads", "Kino", &plan]);
    assert!(set.status.success(), "{set:?}");
    for bad in [r#"{"interval_ms":1,"spots":[]}"#, "{", "[]"] {
        assert!(!cli(&db, &["ads", "Kino", bad]).status.success(), "{bad}");
    }
    assert!(!cli(&db, &["ads", "Nowhere", &plan]).status.success());
    let segment = cli(&db, &["segment", "Kino", media.to_str().unwrap()]);
    assert!(segment.status.success(), "{segment:?}");
    let reply: serde_json::Value = serde_json::from_slice(&segment.stdout).unwrap();
    assert_eq!(reply["interrupt"], true);
    assert_eq!(reply["ad"], false);
    assert_eq!(
        reply["request"]["params"]["item"]["file"],
        film.to_str().unwrap()
    );
    assert!(reply["until_ms"].as_u64().unwrap() > 0);
    assert!(cli(&db, &["ads", "Kino", "none"]).status.success());
    let plain = cli(&db, &["segment", "Kino", media.to_str().unwrap()]);
    let reply: serde_json::Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert_eq!(reply["interrupt"], false);
}
