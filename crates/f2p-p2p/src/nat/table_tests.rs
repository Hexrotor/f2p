use super::*;

#[test]
fn constants_match_expected() {
    // The five table constants.
    assert_eq!(MAPPING_DURATION, Duration::from_secs(60));
    assert_eq!(CACHE_TIME, Duration::from_secs(15));
    assert_eq!(MAPPING_UPDATE, Duration::from_secs(20));
    assert_eq!(REDISCOVERY_THRESHOLD, 3);
    assert_eq!(DISCOVERY_TIMEOUT, Duration::from_secs(10));
}

// The counter only exists to detect a router reboot, which shows up as
// `connection refused`. Renewals must feed it too: after the reboot the
// renewal loop is the only caller left.
#[test]
fn failure_classification_matches_expected() {
    let mut failures = 0u32;
    let mut rediscovering = false;

    // A successful mapping clears the streak.
    assert_eq!(
        Established::Mapped(4242).record(&mut failures, &mut rediscovering),
        4242
    );
    assert_eq!((failures, rediscovering), (0, false));

    // Two refused calls are not enough; the third trips the flag.
    assert_eq!(
        Established::ConnectionRefused.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!(
        Established::ConnectionRefused.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!((failures, rediscovering), (2, false));
    assert_eq!(
        Established::ConnectionRefused.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!((failures, rediscovering), (3, true));

    // While a rediscovery is in flight the flag does not restart it, and the
    // count keeps rising.
    assert_eq!(
        Established::ConnectionRefused.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!((failures, rediscovering), (4, true));

    // A transient error is not evidence of a reboot and resets the streak.
    assert_eq!(
        Established::Transient.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!((failures, rediscovering), (0, true));

    // A zero port with no error changes neither counter.
    assert_eq!(
        Established::ZeroPort.record(&mut failures, &mut rediscovering),
        0
    );
    assert_eq!((failures, rediscovering), (0, true));
}
