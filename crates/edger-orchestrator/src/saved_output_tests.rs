use super::*;

const SETTINGS: SavedOutputSettings = SavedOutputSettings {
    max_bytes_per_app: MIB,
    keep: Duration::from_secs(7 * 24 * 60 * 60),
};

fn line(at_ms: u64, message: &str) -> SavedLine {
    SavedLine {
        at_ms,
        level: "info".into(),
        version: "1.0.0".into(),
        process_id: Some("p-1".into()),
        message: message.into(),
        truncated: None,
        dropped_count: None,
    }
}

fn app(name: &str) -> SavedApp {
    SavedApp::new(name)
}

fn messages(page: &SavedOutputPage) -> Vec<&str> {
    page.lines
        .iter()
        .map(|line| line.message.as_str())
        .collect()
}

fn read(saved: &SavedOutput, name: &str, query: SavedOutputQuery) -> SavedOutputPage {
    saved.settle(SETTLE_WAIT);
    saved.read(&app(name), &query, now_ms()).unwrap()
}

fn bytes_of(saved: &SavedOutput, name: &str) -> u64 {
    let segments = segments_of(&saved.0.dir.join(&app(name).0)).unwrap();
    segments.iter().map(|segment| segment.bytes).sum()
}

/// The first acceptance criterion of the card.
#[test]
fn a_noisy_app_takes_only_its_own_history_and_never_passes_its_quota() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let start = now_ms();
    saved.save(app("quiet"), line(start, "the one that matters"));
    let noise = "x".repeat(400);
    for turn in 0..8_000 {
        saved.save(app("noisy"), line(start + turn, &noise));
        if turn % 1_000 == 0 {
            saved.settle(SETTLE_WAIT);
            assert!(bytes_of(&saved, "noisy") <= MIB, "turn {turn}");
        }
    }
    saved.save(app("noisy"), line(start + 9_000, "the last"));
    let quiet = read(&saved, "quiet", SavedOutputQuery::default());
    assert_eq!(messages(&quiet), ["the one that matters"]);
    let bytes = bytes_of(&saved, "noisy");
    assert!(bytes <= MIB && bytes > MIB / 2, "{bytes}");
    let noisy = read(&saved, "noisy", SavedOutputQuery::default());
    assert_eq!(noisy.lines[0].message, "the last");
    assert_eq!(saved.lost_lines_total(), 0);
}

/// Two instances may begin a segment at the same time, and neither sees the one
/// of the other: each leaves room for both.
#[test]
fn a_new_segment_leaves_room_for_the_one_of_another_instance() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let start = now_ms();
    let noise = "x".repeat(400);
    let folder = saved.0.dir.join(app("noisy").0);
    let (mut newest, mut begun) = (PathBuf::new(), 0);
    for turn in 0..4_000 {
        saved.save(app("noisy"), line(start + turn, &noise));
        saved.settle(SETTLE_WAIT);
        let segments = segments_of(&folder).unwrap();
        let last = segments.iter().max_by_key(|segment| &segment.path).unwrap();
        if last.path != newest {
            newest.clone_from(&last.path);
            begun += 1;
            let before = bytes_of(&saved, "noisy") - last.bytes;
            assert!(before + 2 * SETTINGS.segment_bytes() <= MIB, "turn {turn}");
        }
    }
    assert!(begun > 16, "{begun}");
}

#[test]
fn a_clock_that_goes_back_begins_another_segment() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let now = now_ms();
    saved.save(app("shop"), line(now, "before"));
    saved.save(app("shop"), line(now - 500, "of another thread"));
    saved.save(app("shop"), line(now - 5_000, "after the step"));
    let page = read(&saved, "shop", SavedOutputQuery::default());
    assert_eq!(
        messages(&page),
        ["before", "of another thread", "after the step"]
    );
    let folder = saved.0.dir.join(app("shop").0);
    assert_eq!(segments_of(&folder).unwrap().len(), 2);
}

#[test]
fn the_output_of_the_instance_before_is_read_with_the_new_one_in_one_order() {
    let root = tempfile::tempdir().unwrap();
    let start = now_ms();
    let first = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let second = SavedOutput::start(root.path(), SETTINGS).unwrap();
    for turn in 0..10 {
        let from = if turn % 2 == 0 { &first } else { &second };
        from.save(app("shop"), line(start + turn, &format!("line {turn}")));
    }
    first.settle(SETTLE_WAIT);
    drop(first);
    let mut before = None;
    let mut seen = Vec::new();
    for _ in 0..4 {
        let query = SavedOutputQuery {
            before,
            limit: Some(3),
            ..Default::default()
        };
        let page = read(&second, "shop", query);
        seen.extend(messages(&page).iter().map(ToString::to_string));
        let Some(next) = page.next_cursor else {
            break;
        };
        before = Some(Cursor::parse(&next).unwrap());
    }
    let expected: Vec<_> = (0..10).rev().map(|turn| format!("line {turn}")).collect();
    assert_eq!(seen, expected);
}

/// Lines of the same instant have an order too, or a page would repeat or skip.
#[test]
fn a_page_ends_in_the_middle_of_one_instant() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let at = now_ms();
    for turn in 0..5 {
        saved.save(app("shop"), line(at, &format!("line {turn}")));
    }
    let page = |before| {
        let query = SavedOutputQuery {
            before,
            limit: Some(2),
            ..Default::default()
        };
        read(&saved, "shop", query)
    };
    let first = page(None);
    assert_eq!(messages(&first), ["line 4", "line 3"]);
    let second = page(Cursor::parse(&first.next_cursor.unwrap()));
    assert_eq!(messages(&second), ["line 2", "line 1"]);
    let third = page(Cursor::parse(&second.next_cursor.unwrap()));
    assert_eq!(messages(&third), ["line 0"]);
    assert_eq!(third.next_cursor, None);
}

#[test]
fn a_search_finds_an_old_line_among_many_and_respects_the_filters() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let start = now_ms();
    let mut failed = line(start, "E-mail NOT sent to the person");
    failed.level = "error".into();
    failed.version = "0.9.0".into();
    saved.save(app("shop"), failed);
    for turn in 1..1_500 {
        saved.save(app("shop"), line(start + turn, &"y".repeat(300)));
    }
    let query = |search: &str| SavedOutputQuery {
        search: Some(search.into()),
        ..Default::default()
    };
    assert_eq!(read(&saved, "shop", query("mail not")).lines.len(), 1);
    assert!(read(&saved, "shop", query("absent")).lines.is_empty());
    let by = |version: &str, level: &str| SavedOutputQuery {
        version: Some(version.into()),
        level: Some(level.into()),
        ..Default::default()
    };
    assert_eq!(read(&saved, "shop", by("0.9.0", "error")).lines.len(), 1);
    assert!(read(&saved, "shop", by("0.9.0", "info")).lines.is_empty());
    let until = SavedOutputQuery {
        until_ms: Some(start),
        ..Default::default()
    };
    assert_eq!(read(&saved, "shop", until).lines.len(), 1);
}

#[test]
fn an_old_line_is_not_shown_and_its_file_goes_with_the_folder() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    let keep = SETTINGS.keep.as_millis() as u64;
    saved.save(app("shop"), line(now_ms() - keep - 5_000, "too old"));
    saved.save(app("shop"), line(now_ms() - keep + 60_000, "still kept"));
    let page = read(&saved, "shop", SavedOutputQuery::default());
    assert_eq!(messages(&page), ["still kept"]);
    drop(saved);

    // The next start finds a file that nobody wrote for longer than that.
    let folder = root.path().join(".edger/console-logs").join(app("shop").0);
    let segment = segments_of(&folder).unwrap().remove(0);
    let past = SystemTime::now() - SETTINGS.keep - DAY;
    File::options()
        .append(true)
        .open(&segment.path)
        .unwrap()
        .set_modified(past)
        .unwrap();
    std::fs::write(folder.with_file_name("note.txt"), "of the operator").unwrap();
    let again = SavedOutput::start(root.path(), SETTINGS).unwrap();
    again.settle(SETTLE_WAIT);
    assert!(!folder.exists());
    assert!(folder.with_file_name("note.txt").exists());
}

#[test]
fn a_file_that_another_instance_removed_is_begun_again() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    saved.save(app("shop"), line(now_ms(), "before"));
    saved.settle(SETTLE_WAIT);
    let folder = saved.0.dir.join(app("shop").0);
    std::fs::remove_dir_all(&folder).unwrap();
    saved.save(app("shop"), line(now_ms(), "after"));
    let page = read(&saved, "shop", SavedOutputQuery::default());
    assert_eq!(messages(&page), ["after"]);
}

#[test]
fn a_line_that_was_lost_is_counted_and_the_next_one_says_it() {
    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    saved.save(app("shop"), line(now_ms(), "first"));
    saved.settle(SETTLE_WAIT);
    // A file where the folder was: nothing can be written there.
    let folder = saved.0.dir.join(app("shop").0);
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, "").unwrap();
    saved.save(app("shop"), line(now_ms(), "lost 1"));
    saved.save(app("shop"), line(now_ms(), "lost 2"));
    saved.settle(SETTLE_WAIT);
    assert_eq!(saved.lost_lines_total(), 2);
    std::fs::remove_file(&folder).unwrap();
    saved.save(app("shop"), line(now_ms(), "next"));
    let page = read(&saved, "shop", SavedOutputQuery::default());
    assert_eq!(messages(&page), ["next"]);
    assert_eq!(page.lines[0].dropped_count, Some(2));
    assert_eq!(saved.lost_lines_total(), 2);
}

#[test]
fn a_line_cut_by_a_crash_is_skipped_and_the_files_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let saved = SavedOutput::start(root.path(), SETTINGS).unwrap();
    saved.save(app("shop"), line(now_ms(), "whole"));
    saved.settle(SETTLE_WAIT);
    let folder = saved.0.dir.join(app("shop").0);
    let segment = segments_of(&folder).unwrap().remove(0);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&segment.path), 0o600);
    assert_eq!(mode(&folder), 0o700);
    assert_eq!(mode(&saved.0.dir), 0o700);
    let mut file = File::options().append(true).open(&segment.path).unwrap();
    file.write_all(b"{\"atMs\":1,\"mess").unwrap();
    // A link is never followed.
    std::fs::write(root.path().join("other"), "{}").unwrap();
    std::os::unix::fs::symlink(root.path().join("other"), folder.join("0-a-1.jsonl")).unwrap();
    let page = read(&saved, "shop", SavedOutputQuery::default());
    assert_eq!(messages(&page), ["whole"]);
}

#[test]
fn two_apps_never_share_a_folder_and_a_name_never_leaves_it() {
    assert_eq!(app("@acme/shop"), app("@acme/shop"));
    assert_ne!(app("@acme/shop"), app("shop"));
    assert_ne!(app("@acme/shop"), app("_acme_shop"));
    assert_ne!(app("a.b"), app("a_b"));
    for name in ["../../etc", "@acme/shop", "a/../b", "", "á\n"] {
        let folder = app(name).0;
        let plain = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
        assert!(folder.chars().all(plain), "{folder}");
    }
}

#[test]
fn only_a_cursor_of_the_route_is_read() {
    let cursor = Cursor {
        at_ms: 5,
        segment: "0000000000000005-ab12-1".into(),
        offset: 7,
    };
    assert_eq!(Cursor::parse(&cursor.to_string()), Some(cursor));
    for wrong in ["", "1", "1.2", "1.2.", "x.2.ab", "1.2.../../x", "1.-2.ab"] {
        assert_eq!(Cursor::parse(wrong), None, "{wrong}");
    }
}

#[test]
fn the_variables_have_bounds_and_the_output_is_kept_only_when_asked() {
    let read = |persist: &'static str, mb: &'static str, days: &'static str| {
        SavedOutputSettings::read(move |name| {
            let value = match name {
                PERSIST_VAR => persist,
                MAX_MB_VAR => mb,
                _ => days,
            };
            Some(value.to_string())
        })
    };
    assert_eq!(SavedOutputSettings::read(|_| None), None);
    assert_eq!(read("off", "5", "1"), None);
    assert_eq!(read("maybe", "5", "1"), None);
    let settings = |mb: u64, days: u32| {
        Some(SavedOutputSettings {
            max_bytes_per_app: mb * MIB,
            keep: DAY * days,
        })
    };
    assert_eq!(read("on", "", ""), settings(20, 7));
    assert_eq!(read(" On ", "5", "30"), settings(5, 30));
    assert_eq!(read("on", "0", "91"), settings(20, 7));
    assert_eq!(read("on", "201", "x"), settings(20, 7));
}
