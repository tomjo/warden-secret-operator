use std::time::Duration;

const FIRST: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(300);

/// How long to wait after a number of failures in a row, doubling each time.
pub fn delay(failures: u32) -> Duration {
    FIRST
        .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)))
        .min(LONGEST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_up_to_five_minutes() {
        let delays = [1, 2, 3, 6, 7, 8, u32::MAX].map(|failures| delay(failures).as_secs());
        assert_eq!(delays, [5, 10, 20, 160, 300, 300, 300]);
    }
}
