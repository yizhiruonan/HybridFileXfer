//! Read-only projection of the isolated trial sample's trusted-device table.
//!
//! The scope guard must succeed before the sample's `pairing/trusted.json` is
//! even named. The display-only reader uses the existing trust parser without
//! the authentication loader's corrupt-file recovery. It neither saves data
//! nor reads identity keys. Stale fingerprints are handed to the
//! pure view as suggestions only. The host's trust handlers stay explicitly
//! unwired: no trusted record is ever erased here.
//!
//! Check failures are returned unchanged and are never logged with the
//! caller's path. Tests use only synthetic records in disposable temp samples.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use hfx_receiver::pairing::identity;
use hfx_receiver::pairing::trust::{TrustStore, TrustedDevice};
use hfx_receiver::pairing::wire;
use hfx_receiver::util;

use super::devices::{DevicesModel, TrustedRecord};
use super::pilot_pair_scope;

/// Full lowercase hex of all 32 fingerprint bytes. This is the stable identity
/// key carried by `TrustedRecord::fingerprint` and by cleanup candidates, so
/// the view can match them exactly without relying on display labels or order.
fn full_fingerprint(fingerprint: &[u8; identity::FINGERPRINT_LEN]) -> String {
    let mut out = String::with_capacity(fingerprint.len() * 2);
    for byte in fingerprint {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Fingerprint prefix shown in the list: the first 8 characters of the
/// protocol's lowercase display fingerprint (same as Slint `hint8`).
fn hint8(device: &TrustedDevice) -> String {
    identity::fingerprint_text(&device.fingerprint)
        .chars()
        .take(8)
        .collect()
}

/// Absolute local `last_seen` text, matching Slint `trust_time`: 0 means an old
/// file without a timestamp and is shown as 未知.
fn trust_time(unix_secs: u64) -> String {
    if unix_secs == 0 {
        "未知".to_owned()
    } else {
        util::format_local_datetime(unix_secs)
    }
}

/// Everything the devices page needs from one in-memory store snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TrustProjection {
    /// One view record per stored trusted device, in store order; duplicate
    /// names are preserved and the view itself renders the same-name hint.
    pub records: Vec<TrustedRecord>,
    /// Full fingerprints of `TrustStore::same_name_stale()`; suggestions for
    /// the pure cleanup-confirmation view only, never a deletion list.
    pub stale_fingerprints: Vec<String>,
}

fn project(store: &TrustStore) -> TrustProjection {
    let records = store
        .devices()
        .iter()
        .map(|device| {
            TrustedRecord::new(
                full_fingerprint(&device.fingerprint),
                device.name.clone(),
                hint8(device),
                trust_time(device.last_seen),
            )
        })
        .collect();
    let stale_fingerprints = store
        .same_name_stale()
        .iter()
        .map(|device| full_fingerprint(&device.fingerprint))
        .collect();
    TrustProjection {
        records,
        stale_fingerprints,
    }
}

/// Refresh `model` from the isolated sample's trust table, if this really is an
/// approved isolated pairing sample.
///
/// `check_pairing_directory(exe_dir)` must succeed first; on failure the model
/// is left untouched and the error is returned as-is without logging or
/// appending the sample path. Only then is `pairing/trusted.json` loaded. A
/// missing table is the normal empty state. Existing records are projected
/// for display and stale fingerprints are supplied to the pure view only.
/// Invalid data surfaces an error, leaving both the file and model unchanged.
pub(super) fn refresh(model: &mut DevicesModel, exe_dir: &Path) -> io::Result<()> {
    let store = read_store(exe_dir)?;
    let projection = project(&store);
    model.sync_trusted(projection.records, projection.stale_fingerprints);
    Ok(())
}

fn read_store(exe_dir: &Path) -> io::Result<TrustStore> {
    let pairing_dir = pilot_pair_scope::check_pairing_directory(exe_dir)?;
    TrustStore::read_for_display(&pairing_dir.join(wire::TRUST_FILE))
}

/// Number of records in the isolated sample trust table (0 when missing).
/// Read-only: used at CPUI startup and before starting an engine so a phone
/// paired by six-digit code or QR keeps the core pairing protection enabled
/// for subsequent automatic reconnects in this or a later process.
pub(super) fn trusted_device_count(exe_dir: &Path) -> io::Result<usize> {
    Ok(read_store(exe_dir)?.len())
}

fn parse_fingerprint(text: &str) -> io::Result<[u8; identity::FINGERPRINT_LEN]> {
    let bytes = text.as_bytes();
    if bytes.len() != identity::FINGERPRINT_LEN * 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "指纹长度无效"));
    }
    let mut out = [0u8; identity::FINGERPRINT_LEN];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16);
        let lo = (bytes[i * 2 + 1] as char).to_digit(16);
        match (hi, lo) {
            (Some(hi), Some(lo)) => *slot = ((hi << 4) | lo) as u8,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "指纹不是十六进制",
                ))
            }
        }
    }
    Ok(out)
}

fn save_trust_store(store: &TrustStore) -> io::Result<()> {
    store
        .save()
        .map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))
}

fn load_for_write(exe_dir: &Path) -> io::Result<TrustStore> {
    let pairing_dir = pilot_pair_scope::check_pairing_directory(exe_dir)?;
    let trust_path = pairing_dir.join(wire::TRUST_FILE);
    // Same display parser as refresh(): malformed trust data errors out without
    // quarantining or rewriting the file, and a missing table is simply empty.
    Ok(TrustStore::read_for_display(&trust_path)?.with_path(trust_path))
}

/// Remove one trusted device from `pairing/trusted.json` after the user clicks
/// its row's 「移除」. Returns whether a matching record existed. A malformed or
/// out-of-scope file is rejected without modification.
pub(super) fn remove(exe_dir: &Path, fingerprint_hex: &str) -> io::Result<bool> {
    let fingerprint = parse_fingerprint(fingerprint_hex)?;
    let mut store = load_for_write(exe_dir)?;
    if !store.remove(&fingerprint) {
        return Ok(false);
    }
    save_trust_store(&store)?;
    Ok(true)
}

/// Delete the same-name stale identities suggested by `same_name_stale()`.
/// Returns how many records were removed. Never touches the kept (most
/// recently used) record of each same-name group.
pub(super) fn cleanup_stale(exe_dir: &Path) -> io::Result<usize> {
    let mut store = load_for_write(exe_dir)?;
    let stale = store.same_name_stale();
    if stale.is_empty() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for device in stale {
        if store.remove(&device.fingerprint) {
            removed += 1;
        }
    }
    if removed > 0 {
        save_trust_store(&store)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MARKER_NAME: &str = ".hfx-cpui-pairing-sample";
    const MARKER_CONTENT: &[u8] = b"HFX CPUI isolated pairing sample v1";
    const SAMPLE_PREFIX: &str = "cpui-native-trial-";

    /// Disposable synthetic sample directory. Created only for tests and
    /// removed on drop; never derived from the real executable or user data.
    struct TestSample(PathBuf);

    impl TestSample {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("{SAMPLE_PREFIX}{tag}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("could not prepare synthetic trust sample: {error}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn pairing(&self) -> PathBuf {
            self.0.join(wire::PAIRING_DIR)
        }

        fn trust(&self) -> PathBuf {
            self.pairing().join(wire::TRUST_FILE)
        }

        fn mark(&self) {
            fs::write(self.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        }

        fn write_trust(&self, json: &str) {
            fs::create_dir_all(self.pairing()).unwrap();
            fs::write(self.trust(), json).unwrap();
        }
    }

    impl Drop for TestSample {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Synthetic fingerprints: no real public key, identity file or key is used.
    const FP_NEW: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const FP_OLD: &str = "a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0";
    const FP_UNIQUE: &str = "ffeeddccbbaa998877665544332211000102030405060708090a0b0c0d0e0f10";
    const FP_ZERO_TIME: &str = "1111111111111111111111111111111122222222222222222222222222222222";

    fn fixture_json() -> String {
        // FP_NEW is the most recently seen of the two same-name "Pixel 9" records;
        // FP_OLD is therefore the sole stale suggestion. FP_UNIQUE has its own
        // name and different paired/last-seen values to catch swapped fields.
        let records = [
            format!("{{\"fp\":\"{FP_OLD}\",\"name\":\"Pixel 9\",\"paired_at\":1700000000,\"last_seen\":1700003600}}"),
            format!("{{\"fp\":\"{FP_NEW}\",\"name\":\"Pixel 9\",\"paired_at\":1700001000,\"last_seen\":1700007200}}"),
            format!("{{\"fp\":\"{FP_UNIQUE}\",\"name\":\"Pad 平板\",\"paired_at\":1600000000,\"last_seen\":1600000500}}"),
            format!("{{\"fp\":\"{FP_ZERO_TIME}\",\"name\":\"Legacy\",\"paired_at\":0,\"last_seen\":0}}"),
        ];
        format!("{{\"version\":1,\"devices\":[{}]}}", records.join(","))
    }

    #[test]
    fn projection_keeps_names_hints_dates_and_stale_candidates() {
        let sample = TestSample::new("trust-project");
        sample.mark();
        sample.write_trust(&fixture_json());
        let before = fs::read(sample.trust()).unwrap();
        let store = TrustStore::load(&sample.trust());
        let projection = project(&store);

        let records = &projection.records;
        assert_eq!(records.len(), 4, "store order/count preserved");
        assert_eq!(records[0].fingerprint, FP_OLD);
        assert_eq!(records[0].name, "Pixel 9");
        assert_eq!(records[0].hint, "a1a2a3a4", "first 8 hex chars only");
        assert_eq!(records[0].seen, util::format_local_datetime(1_700_003_600));
        assert_ne!(
            records[0].seen, "未知",
            "last_seen is an absolute local date, not a relative phrase"
        );

        assert_eq!(records[1].fingerprint, FP_NEW);
        assert_eq!(records[1].name, "Pixel 9", "same name is not merged");
        assert_eq!(records[1].hint, "00010203");
        assert_eq!(records[1].seen, util::format_local_datetime(1_700_007_200));

        assert_eq!(records[2].fingerprint, FP_UNIQUE);
        assert_eq!(records[2].name, "Pad 平板", "name text is passed through");
        assert_eq!(records[2].hint, "ffeeddcc");
        assert_eq!(
            records[2].seen,
            util::format_local_datetime(1_600_000_500),
            "seen comes from last_seen, not paired_at"
        );

        assert_eq!(records[3].fingerprint, FP_ZERO_TIME);
        assert_eq!(records[3].name, "Legacy");
        assert_eq!(records[3].hint, "11111111");
        assert_eq!(
            records[3].seen, "未知",
            "timestamp 0 is the old-file unknown"
        );

        assert_eq!(
            projection.stale_fingerprints,
            vec![FP_OLD.to_owned()],
            "only the older same-name record is suggested; exact full fingerprints"
        );
        assert_eq!(
            fs::read(sample.trust()).unwrap(),
            before,
            "projection is read-only"
        );
    }

    #[test]
    fn trusted_device_count_is_read_only_and_zero_when_missing() {
        let sample = TestSample::new("trust-count");
        sample.mark();
        assert_eq!(trusted_device_count(sample.path()).unwrap(), 0);
        sample.write_trust(&fixture_json());
        let before = fs::read(sample.trust()).unwrap();
        assert_eq!(trusted_device_count(sample.path()).unwrap(), 4);
        assert_eq!(
            fs::read(sample.trust()).unwrap(),
            before,
            "counting trusted devices must not modify or rewrite trust data"
        );
        sample.write_trust("not valid JSON");
        assert!(trusted_device_count(sample.path()).is_err());
    }

    #[test]
    fn refresh_feeds_the_real_devices_model_and_writes_nothing() {
        let sample = TestSample::new("trust-refresh");
        sample.mark();
        sample.write_trust(&fixture_json());
        let before = fs::read(sample.trust()).unwrap();
        let mut model = DevicesModel::new();
        model.set_trust_notice("keep existing notice");
        model.sync_trusted(
            vec![TrustedRecord::new(
                "stale-model-row",
                "Old",
                "00000000",
                "before",
            )],
            vec!["stale-model-row".to_owned()],
        );
        assert_eq!(model.trusted_count(), 1);

        refresh(&mut model, sample.path()).expect("synthetic sample passes the scope guard");
        assert_eq!(model.trusted_count(), 4);
        assert!(
            model.cleanup_available(),
            "suggestion entry is offered to the pure view"
        );
        assert!(!model.cleanup_pending());
        assert_eq!(
            model.trust_list_height(),
            174.0,
            "4 rows plus the duplicate-name hint; view derives height from projected rows"
        );
        assert_eq!(
            model.trust_notice, "keep existing notice",
            "refresh does not invent notices"
        );

        // Previewing/confirming is a pure view intent; the sample file is untouched.
        assert!(model.begin_cleanup());
        assert!(model.cleanup_pending());
        let seen_old = util::format_local_datetime(1_700_003_600);
        let expected = format!(
            "准备删除 1 条同名旧身份（每组只保留最近用过的那条）：\n· Pixel 9 a1a2a3a4（上次见到 {seen_old}）\n保留：Pixel 9 00010203"
        );
        assert_eq!(
            model.cleanup_text(),
            expected,
            "projected names/hints/dates feed the pure confirmation text"
        );
        assert_eq!(
            model.confirm_cleanup(),
            Some(super::super::devices::DevicesAction::ConfirmCleanup)
        );
        assert_eq!(model.trusted_count(), 4, "the view never erases records");
        assert_eq!(fs::read(sample.trust()).unwrap(), before);
        let names: Vec<_> = fs::read_dir(sample.pairing())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from(wire::TRUST_FILE)],
            "no tmp/corrupt/side files"
        );
        assert!(!sample
            .path()
            .join(wire::PAIRING_DIR)
            .join("identity.pk8")
            .exists());
    }

    #[test]
    fn a_missing_trust_table_is_the_normal_empty_state_and_creates_nothing() {
        let sample = TestSample::new("trust-empty");
        sample.mark();
        let mut model = DevicesModel::new();
        model.set_trusted(vec![TrustedRecord::new(
            "stale-model-row",
            "Old",
            "00000000",
            "before",
        )]);
        model.set_cleanup_candidates(vec!["stale-model-row".to_owned()]);
        assert_eq!(model.trusted_count(), 1);

        refresh(&mut model, sample.path()).unwrap();
        assert_eq!(
            model.trusted_count(),
            0,
            "previous rows are replaced by the empty sample store"
        );
        assert!(!model.cleanup_available());
        assert!(!model.cleanup_pending());
        assert_eq!(model.cleanup_text(), "");
        assert!(
            !sample.pairing().exists(),
            "refresh must not create the pairing directory"
        );
        assert!(!sample.trust().exists());
    }

    #[test]
    fn malformed_trust_in_an_approved_sample_is_not_renamed_or_replaced() {
        let sample = TestSample::new("trust-malformed");
        sample.mark();
        let body = "not a trust table";
        sample.write_trust(body);
        let mut model = DevicesModel::new();
        model.set_trusted(vec![TrustedRecord::new("row", "手机", "hint", "未知")]);
        assert_eq!(
            refresh(&mut model, sample.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(model.trusted_count(), 1);
        assert_eq!(fs::read_to_string(sample.trust()).unwrap(), body);
        assert!(!sample.trust().with_extension("corrupt").exists());
    }

    #[test]
    fn remove_and_cleanup_mutate_only_the_requested_records() {
        let sample = TestSample::new("trust-mutate");
        sample.mark();
        sample.write_trust(&fixture_json());
        // Removing one specific fingerprint leaves the other records intact.
        assert!(remove(sample.path(), FP_UNIQUE).unwrap());
        let after_remove = fs::read_to_string(sample.trust()).unwrap();
        assert!(!after_remove.contains(FP_UNIQUE));
        assert!(after_remove.contains(FP_OLD));
        assert!(after_remove.contains(FP_NEW));
        // Removing an absent fingerprint is a no-op and does not rewrite the file.
        let before_noop = fs::read(sample.trust()).unwrap();
        assert!(!remove(sample.path(), FP_UNIQUE).unwrap());
        assert_eq!(fs::read(sample.trust()).unwrap(), before_noop);
        // Cleanup deletes only the older same-name identity, keeping the most recent.
        assert_eq!(cleanup_stale(sample.path()).unwrap(), 1);
        let after_cleanup = fs::read_to_string(sample.trust()).unwrap();
        assert!(!after_cleanup.contains(FP_OLD));
        assert!(after_cleanup.contains(FP_NEW));
        assert!(!after_cleanup.contains(FP_UNIQUE));
        assert_eq!(cleanup_stale(sample.path()).unwrap(), 0);
        // Malformed trust data is rejected without being rewritten or quarantined.
        let body = "not a trust table";
        sample.write_trust(body);
        assert_eq!(
            remove(sample.path(), FP_NEW).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            cleanup_stale(sample.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_to_string(sample.trust()).unwrap(), body);
        // Invalid fingerprint text is refused before touching the trust file.
        assert_eq!(
            remove(sample.path(), "not-hex").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read_to_string(sample.trust()).unwrap(), body);
    }

    #[test]
    fn rejected_scope_returns_the_check_error_before_any_trust_read_or_model_change() {
        // A convincing trust file lives here, but the sample is not approved:
        // no marker. If it were loaded, malformed JSON would be quarantined.
        let sample = TestSample::new("trust-rejected");
        sample.write_trust("this malformed payload must never be read");
        let before = fs::read(sample.trust()).unwrap();
        let mut model = DevicesModel::new();
        model.set_trusted(vec![TrustedRecord::new(
            "keep-row", "Keep", "keephint", "seen",
        )]);
        let mut error_text = String::new();
        for exe_dir in [
            sample.path().to_path_buf(),
            sample.path().join("missing-child"),
        ] {
            let error = refresh(&mut model, &exe_dir).expect_err("scope guard must reject");
            error_text = format!("{error} {error:?}");
            assert_eq!(model.trusted_count(), 1, "model untouched on scope failure");
        }
        assert!(
            !error_text.contains(&sample.path().to_string_lossy().to_string()),
            "{error_text}"
        );
        assert!(!error_text.contains("trusted.json"), "{error_text}");
        assert_eq!(
            fs::read(sample.trust()).unwrap(),
            before,
            "unapproved trust file was not even loaded"
        );
        assert!(!sample.trust().with_extension("corrupt").exists());

        // A normal receiver installation beside a would-be marker is rejected too.
        let installed = TestSample::new("trust-installed");
        installed.mark();
        installed.write_trust(&fixture_json());
        fs::write(installed.path().join("config.ini"), b"synthetic").unwrap();
        let before = fs::read(installed.trust()).unwrap();
        let error =
            refresh(&mut model, installed.path()).expect_err("co-location must be rejected");
        assert_eq!(model.trusted_count(), 1);
        assert!(
            !format!("{error} {error:?}").contains(&installed.path().to_string_lossy().to_string())
        );
        assert_eq!(fs::read(installed.trust()).unwrap(), before);
    }
}
