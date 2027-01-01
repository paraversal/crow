//! How busy the Mac is: the load average and the thermal state.

use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemLoad {
    /// The one-minute load average divided by the number of cores.
    pub per_core: f64,
    /// The thermal state is serious or critical.
    pub hot: bool,
}

/// Two cheap system calls; safe from any thread.
pub fn system_load() -> SystemLoad {
    let mut average = [0.0_f64; 1];
    // SAFETY: `average` has room for the one sample asked for.
    let samples = unsafe { libc::getloadavg(average.as_mut_ptr(), 1) };
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let state = NSProcessInfo::processInfo().thermalState();
    SystemLoad {
        per_core: if samples == 1 { average[0] / cores as f64 } else { 0.0 },
        hot: state == NSProcessInfoThermalState::Serious || state == NSProcessInfoThermalState::Critical,
    }
}
