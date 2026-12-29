use crate::dbus::{is_unique_name_disappearance, peer_matches};

#[test]
fn peer_matching_requires_exact_session_owner() {
    assert!(peer_matches(Some(":1.42"), Some(":1.42")));
    assert!(!peer_matches(Some(":1.42"), Some(":1.43")));
    assert!(!peer_matches(Some(":1.42"), None));
    assert!(!peer_matches(None, Some(":1.42")));
    assert!(!peer_matches(None, None));
}

#[test]
fn only_unique_connection_disappearance_counts_as_peer_loss() {
    assert!(is_unique_name_disappearance(":1.42", ":1.42", false));
    assert!(!is_unique_name_disappearance(
        "org.example.App",
        ":1.42",
        false
    ));
    assert!(!is_unique_name_disappearance(":1.42", ":1.43", false));
    assert!(!is_unique_name_disappearance(":1.42", ":1.42", true));
}
