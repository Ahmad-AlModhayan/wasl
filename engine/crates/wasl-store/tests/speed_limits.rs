//! The speed limits are settings the store keeps, and whatever moves file bytes holds their
//! limiters.

use wasl_proto::engine::SpeedLimits;
use wasl_store::Store;

#[test]
fn a_limit_is_kept_and_reaches_the_limiters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wasl.db");
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(SpeedLimits::default(), store.speed_limits());
        // Held before the change: a transfer already running follows it.
        let up = store.upload_limiter();
        store
            .set_speed_limits(SpeedLimits { up: 500_000, down: 0 })
            .unwrap();
        assert_eq!(500_000, up.bytes_per_second());
        store.set_setting("speed_limit_down", "200000").unwrap();
        assert_eq!(200_000, store.download_limiter().bytes_per_second());
    }
    let store = Store::open(&path).unwrap();
    let kept = SpeedLimits {
        up: 500_000,
        down: 200_000,
    };
    assert_eq!(kept, store.speed_limits());
    store.remove_setting("speed_limit_up").unwrap();
    assert_eq!(0, store.speed_limits().up);
}

#[test]
fn a_very_low_limit_is_raised_and_a_word_is_refused() {
    let store = Store::open_in_memory().unwrap();
    store.set_setting("speed_limit_up", "1").unwrap();
    assert_eq!(Some("131072".into()), store.setting("speed_limit_up").unwrap());
    assert!(store.set_setting("speed_limit_up", "fast").is_err());
    assert_eq!(131_072, store.speed_limits().up);
}
