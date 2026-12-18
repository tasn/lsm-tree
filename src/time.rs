// Copyright (c) 2024-present, fjall-rs
// This source code is licensed under both the Apache 2.0 and MIT License
// (found in the LICENSE-* files in the repository)

/// Gets the unix timestamp as a duration
pub fn unix_timestamp() -> std::time::Duration {
    #[cfg(test)]
    if let Some(override_val) = NOW_OVERRIDE.get() {
        return override_val;
    }

    let now = std::time::SystemTime::now();

    #[expect(clippy::expect_used, reason = "trivial")]
    now.duration_since(std::time::SystemTime::UNIX_EPOCH)
        .expect("time went backwards")
}

#[cfg(test)]
thread_local! {
    // NOTE: Thread-local, so tests (which run in parallel threads) cannot
    // see each other's override
    static NOW_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Overrides the current time for the calling thread.
#[cfg(test)]
pub fn set_unix_timestamp_for_test(value: Option<std::time::Duration>) {
    NOW_OVERRIDE.set(value);
}
