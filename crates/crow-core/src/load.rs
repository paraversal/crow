//! When is the Mac too busy to start background work?

/// Runnable threads per core above which no new work starts...
const PAUSE_ABOVE: f64 = 1.0;
/// ...and under which it starts again. The gap keeps it from flapping.
const RESUME_BELOW: f64 = 0.8;

/// `load_per_core` is the one-minute load average divided by the core count; `hot`
/// is the system asking apps to hold back because of heat.
pub fn busy(was_busy: bool, load_per_core: f64, hot: bool) -> bool {
    let limit = if was_busy { RESUME_BELOW } else { PAUSE_ABOVE };
    hot || load_per_core > limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_pauses_above_one_per_core_and_resumes_only_well_below() {
        assert!(!busy(false, 0.95, false));
        assert!(busy(false, 1.1, false));
        assert!(busy(true, 0.9, false), "still paused inside the gap");
        assert!(!busy(true, 0.7, false));
        assert!(busy(false, 0.1, true), "heat alone pauses");
    }
}
