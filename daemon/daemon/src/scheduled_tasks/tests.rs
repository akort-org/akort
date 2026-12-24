use super::*;

#[test]
fn retry_backoff_is_exponential_and_capped() {
    assert_eq!(retry_backoff(1), Duration::from_secs(1));
    assert_eq!(retry_backoff(2), Duration::from_secs(2));
    assert_eq!(retry_backoff(3), Duration::from_secs(4));
    assert_eq!(retry_backoff(4), Duration::from_secs(8));
    assert_eq!(retry_backoff(5), Duration::from_secs(16));
    assert_eq!(retry_backoff(6), Duration::from_secs(30));
    assert_eq!(retry_backoff(20), Duration::from_secs(30));
}
