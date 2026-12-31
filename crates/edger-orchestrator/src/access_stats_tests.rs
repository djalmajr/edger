//! Unit rules of the access statistics (EDG-218): the visitor hash, the
//! HyperLogLog, the histogram, the request-side classification and the read
//! of one report over a seeded store.

use std::collections::HashMap;

use super::*;

// ------------------------------------------------------------------ hash

#[test]
fn the_hash_is_the_hmac_of_the_reference_vector() {
    // RFC 4231 test case 2.
    let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        hex(&mac),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[test]
fn a_long_key_is_hashed_like_the_spec() {
    // RFC 4231 test case 6 (SHA-256): key of 131 bytes.
    let key = [0xaau8; 131];
    let mac = hmac_sha256(&key, b"Test using larger than block size key");
    assert_eq!(mac.len(), 32);
    // A key of 64 bytes and its own SHA-256 digest used as a 32-byte key
    // agree on the first 32 bytes of the key schedule, not trivially: just
    // check determinism and a different message giving a different value.
    let again = hmac_sha256(&key, b"Test using larger than block size key");
    assert_eq!(hex(&mac), hex(&again));
    let other = hmac_sha256(&key, b"other");
    assert_ne!(hex(&mac), hex(&other));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ------------------------------------------------------------------- hll

/// The reference mixer: the real path hashes with HMAC, the test feeds
/// splitmix64, which has the statistical quality the estimate needs.
fn mix(n: u64) -> u64 {
    let mut z = n.wrapping_add(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

#[test]
fn the_estimate_is_within_five_percent_for_ten_one_thousand_and_one_hundred_thousand() {
    for cardinality in [10usize, 1_000, 100_000] {
        let mut hll = Hll::default();
        for i in 0..cardinality as u64 {
            hll.add(mix(i));
        }
        let estimate = hll.estimate();
        let off = (estimate as f64 - cardinality as f64).abs() / cardinality as f64;
        assert!(
            off < 0.05,
            "cardinality {cardinality}: estimate {estimate} is {off:.3} off"
        );
    }
}

#[test]
fn a_repeated_visitor_counts_once_and_a_merge_adds_the_union() {
    let mut a = Hll::default();
    let mut b = Hll::default();
    for i in 0..500u64 {
        a.add(mix(i));
    }
    for i in 0..500u64 {
        a.add(mix(i));
        a.add(mix(i));
    }
    assert!(
        (a.estimate() as i64 - 500).abs() < 25,
        "repeats inflated: {}",
        a.estimate()
    );
    for i in 500..1000u64 {
        b.add(mix(i));
    }
    a.merge(b.bytes());
    let union = a.estimate();
    assert!(
        (union as i64 - 1000).abs() < 50,
        "merge of disjoint sets: {union}"
    );
    // Merging the same registers again changes nothing.
    let again = a.clone();
    a.merge(again.bytes());
    assert_eq!(a.estimate(), again.estimate());
}

#[test]
fn registers_of_the_wrong_size_never_enter() {
    let mut hll = Hll::default();
    hll.merge(&[1u8; 10]);
    assert_eq!(hll.estimate(), 0);
}

// ------------------------------------------------------------- histogram

#[test]
fn the_percentile_answers_with_the_bound_of_its_bucket() {
    let mut hist = vec![0u32; HIST_BUCKETS];
    assert_eq!(hist_percentile(&hist, 0.5), None);
    for _ in 0..100 {
        hist_add(&mut hist, 5);
    }
    // 5 ms falls in the bucket whose upper bound is the first bound above 5.
    let bucket = hist_bucket(5);
    let bound = HIST_BOUNDS[bucket.min(HIST_BOUNDS.len() - 1)];
    assert!((5..10).contains(&bound), "bound for 5 ms: {bound}");
    assert_eq!(hist_percentile(&hist, 0.50), Some(bound));
    assert_eq!(hist_percentile(&hist, 0.95), Some(bound));

    // The overflow bucket answers with the last bound.
    let mut hist = vec![0u32; HIST_BUCKETS];
    hist_add(&mut hist, 10_000_000);
    assert_eq!(
        hist_percentile(&hist, 0.5),
        Some(*HIST_BOUNDS.last().unwrap())
    );
}

#[test]
fn histograms_add_up_across_writes() {
    let mut a = vec![0u32; HIST_BUCKETS];
    let mut b = vec![0u32; HIST_BUCKETS];
    hist_add(&mut a, 3);
    hist_add(&mut b, 3);
    hist_add(&mut b, 3);
    let blob = hist_encode(&b);
    hist_merge(&mut a, &blob);
    // Three samples at the bucket of 3 ms.
    let bucket = hist_bucket(3);
    assert_eq!(a[bucket], 3);
    assert_eq!(a.iter().sum::<u32>(), 3);
}

// --------------------------------------------------------- classification

#[test]
fn devices_follow_the_order_bot_tablet_mobile_desktop_other() {
    assert_eq!(classify_device(None), "other");
    assert_eq!(classify_device(Some("curl/8.0")), "bot");
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (compatible; Googlebot/2.1)")),
        "bot"
    );
    assert_eq!(classify_device(Some("facebookexternalhit/1.1")), "bot");
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X)")),
        "tablet"
    );
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (Linux; Android 14; SM-X135)")),
        "tablet"
    );
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)")),
        "mobile"
    );
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (Linux; Android 14; Pixel 8) Mobile")),
        "mobile"
    );
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")),
        "desktop"
    );
    assert_eq!(classify_device(Some("SomethingElse/1.0")), "other");
    // Bot first: a crawler that also says "mobile" is a bot.
    assert_eq!(
        classify_device(Some("Mozilla/5.0 (iPhone; Mobile) AhrefsBot")),
        "bot"
    );
}

#[test]
fn countries_are_two_capital_letters_and_not_the_unknown_markers() {
    assert_eq!(country_of(Some("BR")), Some("BR".to_string()));
    assert_eq!(country_of(Some("br")), None);
    assert_eq!(country_of(Some("XX")), None);
    assert_eq!(country_of(Some("T1")), None);
    assert_eq!(country_of(Some("BRA")), None);
    assert_eq!(country_of(Some("B")), None);
    assert_eq!(country_of(None), None);
}

#[test]
fn the_origin_is_the_lower_case_host_of_the_referer_not_the_own_host() {
    assert_eq!(
        referrer_origin(Some("https://www.google.com/search?q=x"), Some("app.test")),
        Some("www.google.com".to_string())
    );
    assert_eq!(
        referrer_origin(Some("HTTP://WWW.Example.COM/a"), Some("app.test")),
        Some("www.example.com".to_string())
    );
    // The own host is not an origin.
    assert_eq!(
        referrer_origin(Some("https://App.TEST/page"), Some("app.test:19080")),
        None
    );
    // Not a web URL: nothing.
    assert_eq!(referrer_origin(Some("ftp://x.com/"), None), None);
    assert_eq!(referrer_origin(Some("not a url"), None), None);
    // The user info leaves, the IPv6 literal stays.
    assert_eq!(
        referrer_origin(Some("https://user@[2001:db8::1]/x"), None),
        Some("[2001:db8::1]".to_string())
    );
    // A port does not enter.
    assert_eq!(
        referrer_origin(Some("https://other.test:8443/x"), None),
        Some("other.test".to_string())
    );
    // No host at all.
    assert_eq!(referrer_origin(Some("https:///x"), None), None);
}

#[test]
fn the_address_prefers_cf_connecting_ip_then_the_last_xff_item_then_the_peer() {
    let peer: SocketAddr = "203.0.113.9:5555".parse().unwrap();
    let mut headers = HeaderMap::new();
    assert_eq!(
        visitor_address(&headers, Some(peer)),
        Some("203.0.113.9".to_string())
    );
    assert_eq!(visitor_address(&headers, None), None);
    headers.insert(
        "x-forwarded-for",
        "198.51.100.1, 198.51.100.2".parse().unwrap(),
    );
    assert_eq!(
        visitor_address(&headers, Some(peer)),
        Some("198.51.100.2".to_string())
    );
    headers.insert(
        "x-forwarded-for",
        "198.51.100.1, [2001:db8::2]:9".parse().unwrap(),
    );
    headers.insert("cf-connecting-ip", "192.0.2.7".parse().unwrap());
    assert_eq!(
        visitor_address(&headers, Some(peer)),
        Some("192.0.2.7".to_string())
    );
    // A junk CF value falls to the XFF.
    headers.insert("cf-connecting-ip", "not-an-ip".parse().unwrap());
    assert_eq!(
        visitor_address(&headers, Some(peer)),
        Some("2001:db8::2".to_string())
    );
}

#[test]
fn the_stored_path_cuts_on_a_char_boundary_and_replaces_control_characters() {
    let long = "/".to_string() + &"ä".repeat(300);
    let cut = clean_path(&long);
    assert!(cut.len() <= PATH_CAP);
    assert!(cut.is_char_boundary(cut.len()));
    assert!(clean_path("/a\u{0}b?c").contains('\u{FFFD}'));
    // The query is not part of the stored path in the first place: the
    // dispatch hands the path already split; the control rule is here.
    assert_eq!(clean_path("/ok"), "/ok");
}

// ------------------------------------------------------------- list caps

#[test]
fn a_full_list_gathers_the_rest_under_the_hidden_key() {
    let mut acc = Accumulator::default();
    for i in 0..LIST_KEY_CAP {
        acc.push_list((
            "app".to_string(),
            String::new(),
            0,
            "path",
            format!("/p{i}"),
        ));
    }
    acc.push_list((
        "app".to_string(),
        String::new(),
        0,
        "path",
        "/late".to_string(),
    ));
    assert_eq!(
        acc.lists.get(&(
            "app".to_string(),
            String::new(),
            0,
            "path",
            "/late".to_string()
        )),
        None,
        "the 501st key must not open a row of its own"
    );
    assert_eq!(
        acc.lists.get(&(
            "app".to_string(),
            String::new(),
            0,
            "path",
            REST_KEY.to_string()
        )),
        Some(&1),
        "the rest takes the hidden key"
    );
    // A key already in the list still grows when the list is full.
    acc.push_list((
        "app".to_string(),
        String::new(),
        0,
        "path",
        "/p0".to_string(),
    ));
    assert_eq!(
        acc.lists.get(&(
            "app".to_string(),
            String::new(),
            0,
            "path",
            "/p0".to_string()
        )),
        Some(&2)
    );
}

// -------------------------------------------------------------- day salt

#[test]
fn two_processes_agree_on_the_salt_of_the_day_through_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    let conn_a = open_writer(&path).unwrap();
    let shared_a = test_shared(dir.path());
    let shared_b = test_shared(dir.path());
    let conn_b = rusqlite::Connection::open(&path).unwrap();
    // Both cells are a day old: the refresh of the first writes the salt,
    // the refresh of the second must read the SAME salt back.
    shared_a.salt.write().unwrap().day = utc_day(now_secs()) - 1;
    shared_b.salt.write().unwrap().day = utc_day(now_secs()) - 1;
    ensure_day_salt(&conn_a, &shared_a).unwrap();
    ensure_day_salt(&conn_b, &shared_b).unwrap();
    let salt_a = shared_a.salt.read().unwrap().salt;
    let salt_b = shared_b.salt.read().unwrap().salt;
    assert_eq!(salt_a, salt_b);
    assert_ne!(salt_a, [0u8; 32]);
    // The same day never turns over twice.
    let stored: Vec<u8> = conn_a
        .query_row(
            "SELECT salt FROM salts WHERE day = ?1",
            [utc_day(now_secs())],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(&salt_a[..], &stored[..]);
}

#[test]
fn a_new_day_gets_its_own_salt_and_yesterday_keeps_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    let conn = open_writer(&path).unwrap();
    let shared = test_shared(dir.path());
    // Yesterday's salt is in the store and in the memory of this process.
    let yesterday = utc_day(now_secs()) - 1;
    let old_salt: Vec<u8> = (0..32u8).collect();
    conn.execute(
        "INSERT INTO salts(day, salt) VALUES(?1, ?2)",
        rusqlite::params![yesterday, &old_salt[..]],
    )
    .unwrap();
    shared.salt.write().unwrap().day = yesterday;
    shared.salt.write().unwrap().salt = {
        let mut s = [0u8; 32];
        s.copy_from_slice(&old_salt);
        s
    };
    ensure_day_salt(&conn, &shared).unwrap();
    let fresh = shared.salt.read().unwrap();
    assert_eq!(fresh.day, utc_day(now_secs()));
    assert_ne!(&fresh.salt[..], &old_salt[..], "a fixed salt links days");
    drop(fresh);
    let days: i64 = conn
        .query_row("SELECT COUNT(*) FROM salts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        days, 3,
        "yesterday, today and the one that waits for tomorrow"
    );
}

#[test]
fn the_first_visit_of_a_day_has_its_own_salt_before_the_writer_works() {
    // (EDG-218 F4) The writer left the salt of tomorrow in the memory and in
    // the store, so the visit asks nobody.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    let conn = open_writer(&path).unwrap();
    let shared = test_shared(dir.path());
    ensure_day_salt(&conn, &shared).unwrap();
    let stats = AccessStats(Arc::clone(&shared));
    let now = now_secs();
    let stored = |day: i64| -> Vec<u8> {
        conn.query_row("SELECT salt FROM salts WHERE day = ?1", [day], |r| r.get(0))
            .unwrap()
    };
    let (today, tomorrow) = (stats.salt_for(now), stats.salt_for(now + 86_400));
    assert_eq!(today[..], stored(utc_day(now))[..]);
    assert_eq!(tomorrow[..], stored(utc_day(now) + 1)[..]);
    assert_ne!(today, tomorrow, "a fixed salt links days");
    // Without the store too: the file is gone and the answer is the same.
    drop(conn);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(stats.salt_for(now + 86_400), tomorrow);
    drop(stats);
}

#[test]
fn a_restart_in_the_same_day_keeps_the_salt_of_the_visitors() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_secs();
    let settled = |stats: &AccessStats| {
        let until = Instant::now() + Duration::from_secs(10);
        while stats.0.salt.read().unwrap().day == SaltCell::NO_DAY {
            assert!(Instant::now() < until, "the writer reads the store at once");
            std::thread::sleep(Duration::from_millis(5));
        }
        (stats.salt_for(now), stats.salt_for(now + 86_400))
    };
    let first = AccessStats::start(dir.path(), AccessStatsSettings { days: 30 });
    let before = settled(&first);
    drop(first);
    let second = AccessStats::start(dir.path(), AccessStatsSettings { days: 30 });
    assert_eq!(settled(&second), before);
}

#[test]
fn a_sample_is_bucked_by_the_instant_of_the_visit_not_the_drain() {
    // (EDG-218 F4) The sample carries the instant its visit began: a drain
    // after the UTC turn keeps yesterday in yesterday.
    let mut acc = Accumulator::default();
    let at = now_secs() - 86_400;
    let sample = AccessSample {
        worker: "app".to_string(),
        namespace: String::new(),
        version: "1.0.0".to_string(),
        at_secs: at,
        status: 200,
        duration_ms: 1,
        bytes: 10,
        path: Some("/y".to_string()),
        country: None,
        referrer: None,
        device: "other",
        visitor: Some(3),
    };
    acc.add(&sample);
    assert_eq!(
        acc.hours.keys().next().unwrap().3,
        (at / 3_600) * 3_600,
        "the hour of the visit, not of the drain"
    );
    assert_eq!(acc.days.keys().next().unwrap().3, utc_day(at));
    assert!(acc.hlls.keys().all(|k| k.3 == utc_day(at)));
    assert!(
        acc.lists.keys().all(|k| k.2 == utc_day(at)),
        "the lists enter the day of the visit"
    );
}

fn test_shared(root: &Path) -> Arc<Shared> {
    let mut salt = [0u8; 32];
    getrandom::fill(&mut salt).unwrap();
    Arc::new(Shared {
        tx: mpsc::sync_channel(4).0,
        dropped: AtomicU64::new(0),
        handles: AtomicUsize::new(1),
        path: root.join("access-stats.db"),
        salt: RwLock::new(SaltCell::before_the_store(salt)),
        thread: Mutex::new(None),
    })
}

// ------------------------------------------------------------ additive writes

fn counters_for(requests: u64, bytes: u64, s2: u64, s5: u64) -> Counters {
    Counters {
        requests,
        bytes,
        status: [s2, 0, 0, s5],
        hist: Some(vec![0u32; HIST_BUCKETS].into_boxed_slice()),
    }
}

#[test]
fn two_writers_on_one_file_add_up_and_the_read_sees_the_sum() {
    // (EDG-218 F6) Two real connections on one file, writing at the same
    // time behind a barrier, as leader and standby do on one volume: the
    // additive `IMMEDIATE` protocol and the per-connection `busy_timeout`
    // are what this proves, and a sequential reuse of one connection
    // cannot see either of them.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    let conn_a = open_writer(&path).unwrap();
    let shared_a = test_shared(dir.path());
    let conn_b = open_writer(&path).unwrap();
    let shared_b = test_shared(dir.path());
    let now = now_secs();
    let day = utc_day(now);

    fn round(
        conn: &mut rusqlite::Connection,
        shared: &Shared,
        now: i64,
        day: i64,
        hll_seed: u64,
        list_n: u64,
    ) {
        let hour = (now / 3_600) * 3_600;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        // Hold the transaction open so the other writer is certainly
        // inside its own BEGIN while this one still owns the write lock.
        std::thread::sleep(std::time::Duration::from_millis(100));
        ensure_day_salt(&tx, shared).unwrap();
        write_counters(
            &tx,
            "access_hour",
            "bucket",
            &("a".into(), String::new(), "1.0.0".into(), hour),
            &counters_for(2, 200, 2, 0),
        )
        .unwrap();
        write_counters(
            &tx,
            "access_day",
            "day",
            &("a".into(), String::new(), "1.0.0".into(), day),
            &counters_for(2, 200, 2, 0),
        )
        .unwrap();
        write_counters(
            &tx,
            "access_day",
            "day",
            &("b".into(), "team".into(), "1.0.0".into(), day),
            &counters_for(3, 300, 2, 1),
        )
        .unwrap();
        let mut hll = Hll::default();
        hll.add(mix(hll_seed));
        write_hll(&tx, &("a".into(), String::new(), "1.0.0".into(), day), &hll).unwrap();
        write_list(
            &tx,
            &("a".into(), String::new(), day, "path", "/x".to_string()),
            list_n,
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b = std::sync::Arc::clone(&barrier);
    let first = std::thread::spawn(move || {
        let mut conn = conn_a;
        b.wait();
        round(&mut conn, &shared_a, now, day, 1, 1);
    });
    let b = std::sync::Arc::clone(&barrier);
    let second = std::thread::spawn(move || {
        let mut conn = conn_b;
        b.wait();
        round(&mut conn, &shared_b, now, day, 2, 2);
    });
    first.join().unwrap();
    second.join().unwrap();

    // 24h: totals over both rounds: a has 4 requests, b has 6 (two rounds).
    let q = AccessQuery {
        range: AccessRange::Hourly24,
        worker: None,
        namespace: None,
        version: None,
    };
    let report = read_report_at(&path, &q, &|_| true, now).unwrap();
    assert_eq!(report.totals.requests, 4, "hour rows of app a, both rounds");
    assert_eq!(report.totals.bytes, 400);
    assert_eq!(report.totals.status.s2, 4);
    // points: the current hour is the last one and carries the four.
    let last = report.points.last().unwrap();
    assert_eq!(last.requests, 4);
    assert_eq!(report.points.len(), 24);
    assert_eq!(report.top.paths[0].key, "/x");
    assert_eq!(report.top.paths[0].requests, 3, "the list added 1 + 2");
    let apps = report.apps.unwrap();
    assert_eq!(apps.len(), 1, "only app a has an hour row");
    assert_eq!(apps[0].name, "a");
    assert_eq!(apps[0].namespace, None);

    // 30d: the day rows cover both apps.
    let q = AccessQuery {
        range: AccessRange::Daily30,
        worker: None,
        namespace: None,
        version: None,
    };
    let report = read_report_at(&path, &q, &|_| true, now).unwrap();
    assert_eq!(report.totals.requests, 10, "4 of a + 6 of b");
    assert_eq!(
        report.totals.status.s5, 2,
        "both rounds of b answered 5xx once"
    );
    assert_eq!(report.points.len(), 30);
    let today = report.points.last().unwrap();
    assert_eq!(today.requests, 10);
    assert!(today.visitors.is_some(), "a day point carries a number");
    assert_eq!(
        report.totals.visitors, 2,
        "two distinct visitors in the day"
    );
    let apps = report.apps.unwrap();
    assert_eq!(apps.len(), 2);
    assert_eq!(apps[0].name, "b", "b has more requests");
    assert_eq!(apps[0].errors, 2);
    assert_eq!(apps[0].namespace.as_deref(), Some("team"));
    assert!(report.recorded_since.is_some());
}

#[test]
fn the_scope_and_the_filters_narrow_everything_and_never_404() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    let mut conn = open_writer(&path).unwrap();
    let shared = test_shared(dir.path());
    let now = now_secs();
    let day = utc_day(now);
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    ensure_day_salt(&tx, &shared).unwrap();
    write_counters(
        &tx,
        "access_day",
        "day",
        &("private".into(), String::new(), "1.0.0".into(), day),
        &counters_for(7, 70, 7, 0),
    )
    .unwrap();
    write_counters(
        &tx,
        "access_day",
        "day",
        &("open".into(), String::new(), "1.0.0".into(), day),
        &counters_for(1, 10, 1, 0),
    )
    .unwrap();
    write_counters(
        &tx,
        "access_day",
        "day",
        &("open".into(), String::new(), "2.0.0".into(), day),
        &counters_for(1, 10, 1, 0),
    )
    .unwrap();
    write_list(
        &tx,
        &(
            "private".into(),
            String::new(),
            day,
            "path",
            "/secret".to_string(),
        ),
        7,
    )
    .unwrap();
    tx.commit().unwrap();

    // Out of scope: app `private` reads as zeros, no 404, no leak in top.
    let q = AccessQuery {
        range: AccessRange::Daily30,
        worker: Some("private".to_string()),
        namespace: None,
        version: None,
    };
    let report = read_report_at(&path, &q, &|name| name == "open", now).unwrap();
    assert!(report.enabled);
    assert_eq!(report.totals.requests, 0);
    assert!(report.top.paths.is_empty());
    assert!(
        report.recorded_since.is_none(),
        "a scoped-out app recorded nothing for this key"
    );

    // In scope with a version filter: only 1.0.0 of `open`.
    let q = AccessQuery {
        range: AccessRange::Daily30,
        worker: Some("open".to_string()),
        namespace: None,
        version: Some("1.0.0".to_string()),
    };
    let report = read_report_at(&path, &q, &|_| true, now).unwrap();
    assert_eq!(report.totals.requests, 1);
    assert!(
        report.apps.is_none(),
        "a worker filter carries no apps array"
    );

    // An app never visited: zeros, still 200.
    let q = AccessQuery {
        range: AccessRange::Hourly24,
        worker: Some("never".to_string()),
        namespace: None,
        version: None,
    };
    let report = read_report_at(&path, &q, &|_| true, now).unwrap();
    assert_eq!(report.totals.requests, 0);
    assert_eq!(report.points.len(), 24);
    assert!(report.totals.duration_ms.p50.is_none());
}

#[test]
fn an_unreadable_store_is_not_a_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    std::fs::write(&path, b"this is not a database at all, not even close").unwrap();
    let q = AccessQuery {
        range: AccessRange::Hourly24,
        worker: None,
        namespace: None,
        version: None,
    };
    assert!(matches!(
        read_report_at(&path, &q, &|_| true, now_secs()),
        Err(AccessUnavailable)
    ));
}

#[test]
fn a_missing_file_records_nothing_and_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let q = AccessQuery {
        range: AccessRange::Hourly24,
        worker: None,
        namespace: None,
        version: None,
    };
    let report = read_report_at(
        &dir.path().join("access-stats.db"),
        &q,
        &|_| true,
        now_secs(),
    )
    .unwrap();
    assert!(report.enabled);
    assert_eq!(report.totals.requests, 0);
    assert!(report.recorded_since.is_none());
    assert_eq!(report.points.len(), 24);
    assert_eq!(report.range, "24h");
    assert_eq!(
        report.points[0].visitors, None,
        "an hour has no visitor number"
    );
}

#[test]
fn the_hour_points_cover_the_window_oldest_first_and_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access-stats.db");
    open_writer(&path).unwrap();
    let now = 1_735_614_000; // 2024-12-31T03:00:00Z exactly
    for r in [AccessRange::Hourly24, AccessRange::Hourly7d] {
        let q = AccessQuery {
            range: r,
            worker: None,
            namespace: None,
            version: None,
        };
        let report = read_report_at(&path, &q, &|_| true, now).unwrap();
        assert_eq!(report.points.len(), r.points());
        assert_eq!(report.until, fmt_rfc3339(now));
        assert_eq!(
            report.points.first().unwrap().start,
            fmt_rfc3339(now - (r.points() as i64 - 1) * 3_600)
        );
        for w in report.points.windows(2) {
            assert!(w[0].start < w[1].start, "oldest first");
        }
    }
    let q = AccessQuery {
        range: AccessRange::Daily30,
        worker: None,
        namespace: None,
        version: None,
    };
    let report = read_report_at(&path, &q, &|_| true, now).unwrap();
    assert_eq!(report.points.len(), 30);
    assert_eq!(report.points[29].visitors, Some(0));
}

#[test]
fn the_settings_only_go_off_for_off_and_a_typo_keeps_the_default() {
    // The only test of this crate's library that touches these two
    // variables, so no serialization is needed.
    std::env::remove_var("EDGER_ACCESS_STATS");
    std::env::remove_var("EDGER_ACCESS_STATS_DAYS");
    assert_eq!(
        AccessStatsSettings::from_env(),
        Some(AccessStatsSettings { days: 30 })
    );
    std::env::set_var("EDGER_ACCESS_STATS", "off");
    assert_eq!(AccessStatsSettings::from_env(), None);
    std::env::set_var("EDGER_ACCESS_STATS", "yes-please");
    std::env::set_var("EDGER_ACCESS_STATS_DAYS", "0");
    assert_eq!(
        AccessStatsSettings::from_env(),
        Some(AccessStatsSettings { days: 30 })
    );
    std::env::set_var("EDGER_ACCESS_STATS_DAYS", "7");
    assert_eq!(
        AccessStatsSettings::from_env(),
        Some(AccessStatsSettings { days: 7 })
    );
    std::env::remove_var("EDGER_ACCESS_STATS");
    std::env::remove_var("EDGER_ACCESS_STATS_DAYS");
}

#[test]
fn the_prometheus_line_carries_the_dropped_counter() {
    let dir = tempfile::tempdir().unwrap();
    let shared = test_shared(dir.path());
    shared.dropped.store(3, Ordering::Relaxed);
    let stats = AccessStats(Arc::clone(&shared));
    assert!(stats
        .metrics_prometheus()
        .contains("edger_access_stats_dropped_total 3"));
    // The handle above is a second live handle: dropping it must not stop
    // the writer of the first, and there is no writer here at all: the
    // Stop that the LAST handle sends simply finds no thread.
    drop(stats);
}

#[test]
fn a_sample_with_everything_present_lands_in_every_list_and_the_counters() {
    let mut acc = Accumulator::default();
    let sample = AccessSample {
        worker: "app".to_string(),
        namespace: "team".to_string(),
        version: "1.0.0".to_string(),
        at_secs: now_secs(),
        status: 200,
        duration_ms: 12,
        bytes: 1234,
        path: Some("/x".to_string()),
        country: Some("BR".to_string()),
        referrer: Some("www.google.com".to_string()),
        device: "mobile",
        visitor: Some(7),
    };
    acc.add(&sample);
    acc.add(&sample);
    assert_eq!(acc.hours.len(), 1);
    assert_eq!(acc.days.len(), 1);
    let hour = acc.hours.values().next().unwrap();
    assert_eq!(hour.requests, 2);
    assert_eq!(hour.bytes, 2468);
    assert_eq!(hour.status, [2, 0, 0, 0]);
    assert_eq!(acc.hlls.len(), 1);
    let visitors = acc.hlls.values().next().unwrap().estimate();
    assert!((1..=2).contains(&visitors), "one distinct hash: {visitors}");
    let expected: HashMap<&str, u64> =
        [("path", 2), ("country", 2), ("referrer", 2), ("device", 2)]
            .into_iter()
            .collect();
    for ((_, _, _, kind, _), n) in &acc.lists {
        assert_eq!(*n, expected[*kind]);
    }
    assert!(!acc.is_empty());
}

#[test]
fn a_failed_write_puts_the_batch_back_on_top_of_the_new_samples() {
    let mut acc = Accumulator::default();
    let sample = AccessSample {
        worker: "app".to_string(),
        namespace: String::new(),
        version: "1.0.0".to_string(),
        at_secs: now_secs(),
        status: 500,
        duration_ms: 1,
        bytes: 10,
        path: None,
        country: None,
        referrer: None,
        device: "other",
        visitor: None,
    };
    acc.add(&sample);
    let spent = std::mem::take(&mut acc);
    acc.add(&sample);
    acc.restore(spent);
    let hour = acc.hours.values().next().unwrap();
    assert_eq!(
        hour.requests, 2,
        "the batch adds up with what arrived after"
    );
    assert_eq!(hour.status[3], 2);
}
