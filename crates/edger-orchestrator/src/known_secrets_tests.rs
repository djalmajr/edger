use super::{
    force_next_build_failure, json_escaped, KnownSecrets, MAX_KNOWN_BYTES, MAX_KNOWN_SECRETS,
    MIN_SECRET_LEN,
};

fn with(values: &[&str]) -> KnownSecrets {
    let known = KnownSecrets::new();
    for value in values {
        known.register(value);
    }
    known
}

#[test]
fn a_value_in_the_middle_is_replaced_and_the_rest_stays() {
    let known = with(&["canary-value-1234"]);
    assert_eq!(
        known.redact("before canary-value-1234 after"),
        "before [redacted] after"
    );
    assert_eq!(known.redact("no secret here"), "no secret here");
}

#[test]
fn a_value_at_the_start_and_repeated_is_replaced_every_time() {
    let known = with(&["canary-value-1234"]);
    assert_eq!(
        known.redact("canary-value-1234 and canary-value-1234 again"),
        "[redacted] and [redacted] again"
    );
}

#[test]
fn one_value_inside_another_uses_the_longest_match() {
    let known = with(&["abcdefgh", "cdefghij"]);
    // Both forms present: the longer value wins at the leftmost position.
    assert_eq!(known.redact("xxabcdefghijyy"), "xx[redacted]yy");
    assert_eq!(known.redact("xxabcdefghyy"), "xx[redacted]yy");
    assert_eq!(known.redact("xxcdefghijyy"), "xx[redacted]yy");
}

#[test]
fn overlapping_values_do_not_leave_a_piece() {
    let known = with(&["canary-one-two", "nary-one-two-three"]);
    let redacted = known.redact("canary-one-two-three");
    assert!(!redacted.contains("canary-one-two"));
    assert!(!redacted.contains("nary-one-two-three"));
    assert_eq!(redacted, "[redacted]");
}

/// The overlap case of the correction: matches 0..10, 5..15 and 20..28.
/// The second match must not leak the rest of its value when a third
/// match follows.
#[test]
fn overlapping_matches_do_not_leak_into_the_next_segment() {
    let known = with(&["ABCDEFGHIJ", "FGHIJKLMNO", "ZZZZZZZZ"]);
    assert_eq!(
        known.redact("ABCDEFGHIJKLMNO and ZZZZZZZZ end"),
        "[redacted] and [redacted] end"
    );
}

#[test]
fn seven_bytes_is_not_searched_and_eight_bytes_is() {
    let known = with(&["1234567", "12345678"]);
    assert_eq!(known.known_count(), 1);
    assert_eq!(known.redact("1234567"), "1234567");
    assert_eq!(known.redact("12345678"), "[redacted]");
    assert_eq!(MIN_SECRET_LEN, 8);
}

#[test]
fn a_multiline_value_is_searched_line_by_line() {
    let value = "-----BEGIN-----\nabcdefghijklmnop\n-----END-----";
    let known = with(&[value]);
    // The whole value is present as one line in the text.
    assert_eq!(known.redact(value), "[redacted]");
    // A single long line on its own is also searched.
    assert_eq!(
        known.redact("line: abcdefghijklmnop done"),
        "line: [redacted] done"
    );
    // A short line of the value is not searched alone.
    assert_eq!(known.redact("-----BEGIN-----"), "-----BEGIN-----");
}

#[test]
fn a_short_line_of_a_multiline_value_is_not_searched_alone() {
    let known = with(&["short\nabcdefghijklmnop"]);
    assert_eq!(known.redact("short"), "short");
    assert_eq!(known.redact("abcdefghijklmnop"), "[redacted]");
}

#[test]
fn quotes_and_backslashes_are_searched_in_their_json_form() {
    let known = with(&[r#"va"lue\12345"#]);
    assert_eq!(
        known.redact(r#"va"lue\12345"#.to_string().as_str()),
        "[redacted]"
    );
    assert_eq!(
        known.redact(r#"message="va\"lue\\12345" tail"#),
        "message=\"[redacted]\" tail"
    );
    assert_eq!(json_escaped(r#"a"b\c"#), r#"a\"b\\c"#);
    assert_eq!(json_escaped("a\nb\tc"), r"a\nb\tc");
}

#[test]
fn utf8_values_are_replaced_by_characters_not_bytes() {
    let known = with(&["segredo-café-123"]);
    assert_eq!(known.redact("x segredo-café-123 y"), "x [redacted] y");
}

#[test]
fn a_value_registered_twice_counts_once_and_is_newest() {
    let known = with(&["first-canary-1", "second-canary-2", "first-canary-1"]);
    assert_eq!(known.known_count(), 2);
    assert_eq!(
        known.redact("first-canary-1 second-canary-2"),
        "[redacted] [redacted]"
    );
}

#[test]
fn the_limit_forgets_the_oldest_value_not_delivered_again() {
    let known = KnownSecrets::new();
    // Only the last one builds: an automaton for each takes a minute here.
    for index in 0..MAX_KNOWN_SECRETS {
        known.enter(&format!("canary-{index:05}"));
    }
    known.register(&format!("canary-{MAX_KNOWN_SECRETS:05}"));
    assert_eq!(known.known_count(), MAX_KNOWN_SECRETS);
    assert_eq!(known.redact("canary-00000"), "canary-00000");
    assert_eq!(known.redact("canary-00001"), "[redacted]");
    assert_eq!(
        known.redact(&format!("canary-{MAX_KNOWN_SECRETS:05}")),
        "[redacted]"
    );
    // Delivered again, it survives the next eviction.
    known.register("canary-00001");
    for index in (MAX_KNOWN_SECRETS + 1)..=(MAX_KNOWN_SECRETS + 2) {
        known.register(&format!("canary-{index:05}"));
    }
    assert_eq!(known.redact("canary-00001"), "[redacted]");
    assert_eq!(known.redact("canary-00002"), "canary-00002");
}

#[test]
fn a_new_value_does_not_forget_an_older_one() {
    let known = with(&["old-canary-1111", "new-canary-2222"]);
    assert_eq!(known.redact("old-canary-1111"), "[redacted]");
    assert_eq!(known.redact("new-canary-2222"), "[redacted]");
}

#[test]
fn debug_shows_nothing() {
    let known = with(&["canary-value-1234"]);
    let shown = format!("{known:?}");
    assert!(!shown.contains("canary-value-1234"), "{shown}");
}

#[test]
fn empty_known_secrets_leave_text_untouched() {
    let known = KnownSecrets::new();
    assert!(known.is_empty());
    assert_eq!(known.redact("anything at all"), "anything at all");
}

#[test]
fn redact_bytes_handles_non_utf8_input() {
    let known = with(&["canary-value-1234"]);
    let input = b"\xff\xfe canary-value-1234 \xff";
    assert_eq!(
        known.redact_bytes(input).as_ref(),
        &b"\xff\xfe [redacted] \xff"[..]
    );
}

#[test]
fn a_long_line_is_searched_in_its_json_escaped_form() {
    // A JSON credential: every long line carries quotes.
    let value = "{\"key\": \"abcdefghijklmnop\"}";
    let known = with(&[value]);
    assert_eq!(
        known.redact(r#"{\"key\": \"abcdefghijklmnop\"}"#),
        "[redacted]"
    );
}

#[test]
fn the_byte_limit_forgets_the_oldest_value() {
    // Each value is 400 distinct quoted lines of 320 bytes: its
    // searched forms add up to about 520 KiB, so 9 values cross
    // 4 MiB far before the count limit (4096 values).
    let make = |index: usize| {
        (0..400)
            .map(|line| format!("\"{index:04}-{line:04}-{}\"", "a".repeat(308)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let known = KnownSecrets::new();
    for index in 0..9 {
        known.register(&make(index));
    }
    assert!(known.known_count() < 9);
    assert!(known.known_bytes() <= MAX_KNOWN_BYTES);
    assert_eq!(known.redact(&make(0)), make(0));
    assert_eq!(known.redact(&make(8)), "[redacted]");
}

#[test]
fn a_failed_build_still_redacts_value_by_value() {
    let known = KnownSecrets::new();
    force_next_build_failure();
    known.register("build-failure-canary-1");
    assert_eq!(
        known.redact("leak build-failure-canary-1 tail"),
        "leak [redacted] tail"
    );
    assert_eq!(
        known.redact("leak build-failure-canary-1 build-failure-canary-1"),
        "leak [redacted] [redacted]"
    );
    // One value that begins inside another leaves no piece, as with it.
    super::force_next_build_failure();
    let known = with(&["abcdefgh", "ghijklmnop"]);
    super::force_next_build_failure();
    known.register("another-canary");
    assert_eq!(known.redact("<abcdefghijklmnop>"), "<[redacted]>");
}

/// Kept and not built: the automaton of such a value takes minutes in this
/// profile, and a value of the vault has at most 16 KiB.
#[test]
fn a_value_above_the_byte_limit_is_known_all_the_same() {
    let known = with(&["first-canary-00"]);
    let huge = "k".repeat(super::MAX_KNOWN_BYTES + 1);
    assert!(known.enter(&huge).is_some());
    assert_eq!(known.known_count(), 1);
    assert_eq!(known.forms()[0][0].len(), huge.len());
}

#[test]
fn a_truncated_tail_that_starts_a_value_is_redacted() {
    let known = with(&["abcdefghijklmnop"]);
    // Exactly eight bytes of the beginning: the boundary.
    assert_eq!(
        known.redact_truncated_tail("prefix abcdefgh"),
        "prefix [redacted]"
    );
    // Seven bytes: not enough to tell.
    assert_eq!(
        known.redact_truncated_tail("prefix abcdefg"),
        "prefix abcdefg"
    );
    // The cut mark is kept.
    assert_eq!(
        known.redact_truncated_tail("prefix abcdefghijklmn…"),
        "prefix [redacted]…"
    );
    // Cut twice on its way.
    assert_eq!(
        known.redact_truncated_tail("prefix abcdefghijklmn……"),
        "prefix [redacted]……"
    );
}

#[test]
fn a_truncated_tail_of_a_six_kib_value_is_redacted() {
    let value = "k".repeat(6 * 1024);
    let known = with(&[value.as_str()]);
    let cut = &value[..4 * 1024];
    assert_eq!(
        known.redact_truncated_tail(&format!("head {cut}")),
        "head [redacted]"
    );
}

/// The answer is the one of comparing the end of the text with each beginning of
/// each form, over texts that share most of their bytes.
#[test]
fn a_truncated_tail_is_looked_up_as_if_every_form_was_compared() {
    let values = [
        "aaaaaaaaaaaaaaaaaaaa",
        "aaaaaaaaab\"aaaaaaaaaaa",
        "abababababababab\nbaaaaaaaaaaaaaaaaaab",
        "\u{e9}abababab\u{e9}abab",
        "bbbbbbbbb",
    ];
    let known = with(&values);
    let forms: Vec<Vec<u8>> = values.iter().flat_map(|it| super::patterns(it)).collect();
    let starts = |tail: &str| {
        forms
            .iter()
            .any(|form| form.len() > tail.len() && form.starts_with(tail.as_bytes()))
    };
    let mut replaced = 0;
    for seed in 0..4096_u32 {
        let text: String = (0..12)
            .map(|at| if seed >> at & 1 == 1 { 'b' } else { 'a' })
            .collect();
        for text in [
            text.clone(),
            format!("\u{e9}{text}"),
            format!("{text}\\\"a"),
        ] {
            let longest = text
                .char_indices()
                .map(|(at, _)| at)
                .find(|at| text.len() - at >= super::MIN_SECRET_LEN && starts(&text[*at..]));
            let expected = longest.map_or(text.clone(), |at| format!("{}[redacted]", &text[..at]));
            assert_eq!(known.redact_truncated_tail(&text), expected, "{text}");
            replaced += u32::from(longest.is_some());
        }
    }
    assert!(replaced > 100, "{replaced}");
}

#[test]
fn a_duplicate_registration_does_not_rebuild() {
    let known = with(&["dup-canary-00000", "dup-canary-00999"]);
    let before = super::BUILDS.with(|builds| builds.get());
    for _ in 0..200 {
        known.register("dup-canary-00000");
    }
    assert_eq!(super::BUILDS.with(|builds| builds.get()), before);
    assert_eq!(known.redact("dup-canary-00000"), "[redacted]");
    assert_eq!(known.redact("dup-canary-00999"), "[redacted]");
}

/// Two processes of an app start together with a new secret: the second one
/// must not get it while the first registration is still at work.
#[test]
fn a_duplicate_of_a_value_on_its_way_waits_for_the_automaton() {
    let known = with(&["an-older-value"]);
    let first = known.enter("race-canary-77");
    assert_eq!(known.redact("race-canary-77"), "race-canary-77");
    known.register("race-canary-77");
    assert_eq!(known.redact("race-canary-77"), "[redacted]");
    known.install(first.expect("a new value has to be installed"));
    assert_eq!(known.redact("race-canary-77"), "[redacted]");
    assert_eq!(known.redact("an-older-value"), "[redacted]");
}

#[test]
fn concurrent_registrations_lose_no_value() {
    let known = std::sync::Arc::new(KnownSecrets::new());
    let reader = std::sync::Arc::clone(&known);
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let known = std::sync::Arc::clone(&known);
            scope.spawn(move || {
                for index in 0..50 {
                    known.register(&format!("conc-{thread}-{index:03}-value"));
                }
            });
        }
        scope.spawn(move || {
            for _ in 0..100 {
                let _ = reader.redact("conc-0-000-value");
            }
        });
    });
    assert_eq!(known.known_count(), 200);
    for thread in 0..4 {
        for index in 0..50 {
            let value = format!("conc-{thread}-{index:03}-value");
            assert_eq!(known.redact(&value), "[redacted]", "{value}");
        }
    }
}
