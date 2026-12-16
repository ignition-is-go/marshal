/// Retry delay: 5 s, doubling, capped at 5 min.
pub fn backoff_ms(failures: u32) -> i64 {
    let exponent = failures.saturating_sub(1).min(16);
    (5_000i64 << exponent).min(300_000)
}

#[cfg(test)]
mod tests {
    use super::backoff_ms;

    #[test]
    fn backoff_starts_at_five_seconds_doubles_and_stops_at_five_minutes() {
        assert_eq!(backoff_ms(0), 5_000);
        assert_eq!(backoff_ms(1), 5_000);
        assert_eq!(backoff_ms(2), 10_000);
        assert_eq!(backoff_ms(3), 20_000);
        assert_eq!(backoff_ms(7), 300_000);
        assert_eq!(backoff_ms(500), 300_000);
    }
}
