//! How long each WardenSecret has to wait before it is checked again.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use kube::ResourceExt;

use crate::backoff;
use crate::crd::WardenSecret;

/// Changes that follow each other quickly, including our own, cause at most one check in this time.
const BETWEEN_CHECKS: Duration = Duration::from_secs(1);

/// By the uid of the WardenSecret.
#[derive(Default)]
pub struct Pauses(Mutex<HashMap<String, Pause>>);

struct Pause {
    /// A changed spec does not have to wait.
    generation: Option<i64>,
    /// Failures in a row.
    failures: u32,
    until: Instant,
}

impl Pauses {
    pub fn after_success(&self, warden_secret: &WardenSecret) {
        self.set(warden_secret, 0, BETWEEN_CHECKS);
    }

    /// Returns how long to wait before the next attempt: `delay`, or else longer after each failure.
    pub fn after_failure(&self, warden_secret: &WardenSecret, delay: Option<Duration>) -> Duration {
        let earlier = self
            .lock()
            .get(&warden_secret.uid().unwrap_or_default())
            .filter(|pause| pause.generation == warden_secret.metadata.generation)
            .map_or(0, |pause| pause.failures);
        // Waiting for the vault server says nothing about the WardenSecret itself.
        let failures = match delay {
            Some(_) => earlier,
            None => earlier.saturating_add(1),
        };
        let delay = delay.unwrap_or_else(|| backoff::delay(failures));
        self.set(warden_secret, failures, delay);
        delay
    }

    pub fn remaining(&self, warden_secret: &WardenSecret) -> Option<Duration> {
        self.lock()
            .get(&warden_secret.uid().unwrap_or_default())
            .filter(|pause| pause.generation == warden_secret.metadata.generation)
            .map(|pause| pause.until.saturating_duration_since(Instant::now()))
            .filter(|delay| !delay.is_zero())
    }

    /// Ends the wait after a failure, except for the short time between two checks.
    pub fn shorten(&self, uid: &str) {
        if let Some(pause) = self.lock().get_mut(uid) {
            pause.failures = 0;
            pause.until = pause.until.min(Instant::now() + BETWEEN_CHECKS);
        }
    }

    pub fn remove(&self, uid: &str) {
        self.lock().remove(uid);
    }

    fn set(&self, warden_secret: &WardenSecret, failures: u32, delay: Duration) {
        self.lock().insert(
            warden_secret.uid().unwrap_or_default(),
            Pause {
                generation: warden_secret.metadata.generation,
                failures,
                until: Instant::now() + delay,
            },
        );
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Pause>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::v2::WardenSecretSpec;

    fn warden_secret(generation: i64) -> WardenSecret {
        let spec = WardenSecretSpec {
            type_: "Opaque".to_owned(),
            item: "/item".to_owned(),
        };
        let mut warden_secret = WardenSecret::new("name", spec);
        warden_secret.metadata.uid = Some("uid".to_owned());
        warden_secret.metadata.generation = Some(generation);
        warden_secret
    }

    fn remaining(pauses: &Pauses, generation: i64) -> u64 {
        pauses
            .remaining(&warden_secret(generation))
            .map_or(0, |delay| delay.as_secs_f32().ceil() as u64)
    }

    #[test]
    fn waits_longer_after_each_failure_unless_the_spec_changes() {
        let pauses = Pauses::default();
        let fail = |generation, delay| {
            pauses
                .after_failure(&warden_secret(generation), delay)
                .as_secs()
        };
        assert_eq!(remaining(&pauses, 1), 0);
        assert_eq!([fail(1, None), fail(1, None)], [5, 10]);
        assert_eq!(remaining(&pauses, 1), 10);
        assert_eq!(remaining(&pauses, 2), 0);
        // An outage of the vault server does not count.
        let outage = Duration::from_secs(70);
        assert_eq!([fail(1, Some(outage)), fail(1, None)], [70, 20]);
        assert_eq!(fail(2, None), 5);
        pauses.after_success(&warden_secret(2));
        assert_eq!(remaining(&pauses, 2), 1);
        assert_eq!(fail(2, None), 5);
    }

    #[test]
    fn a_wait_can_be_shortened_but_not_extended() {
        let pauses = Pauses::default();
        pauses.shorten("uid");
        assert_eq!(remaining(&pauses, 1), 0);
        pauses.after_failure(&warden_secret(1), Some(Duration::from_secs(300)));
        pauses.shorten("uid");
        assert_eq!(remaining(&pauses, 1), 1);
        // Changes that keep coming do not postpone the check.
        let until = pauses.lock()["uid"].until;
        std::thread::sleep(Duration::from_millis(5));
        pauses.shorten("uid");
        assert_eq!(pauses.lock()["uid"].until, until);
    }
}
