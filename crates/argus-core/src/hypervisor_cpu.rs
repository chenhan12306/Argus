//! Physical CPU utilization when Hyper-V classic or core scheduler accounts
//! guest work outside the root partition's time and idle-cycle counters.

#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(windows)]
use windows::Win32::System::Performance::PDH_HCOUNTER;
#[cfg(windows)]
use windows::core::w;

#[cfg(windows)]
use crate::cycles::CycleUsage;
#[cfg(windows)]
use crate::nt;
#[cfg(windows)]
use crate::pdh::{self, Query};
#[cfg(windows)]
use crate::util::AlignedBuf;

/// Hypervisor scheduler types from `SystemHypervisorInformation` /
/// Microsoft-Windows-Hyper-V-Hypervisor event ID 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum HypervisorScheduler {
    ClassicSmtDisabled = 1,
    Classic = 2,
    Core = 3,
    Root = 4,
}

impl HypervisorScheduler {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::ClassicSmtDisabled),
            2 => Some(Self::Classic),
            3 => Some(Self::Core),
            4 => Some(Self::Root),
            _ => None,
        }
    }

    fn uses_physical_counters(self) -> bool {
        !matches!(self, Self::Root)
    }
}

/// Maps `\Hyper-V Hypervisor Logical Processor(Hv LP N)` instance names to the
/// dense logical index (sorted by processor group and index).
pub(crate) fn parse_hv_lp_index(name: &str) -> Option<usize> {
    const PREFIX: &str = "Hv LP ";
    name.strip_prefix(PREFIX)
        .and_then(|rest| rest.trim().parse::<usize>().ok())
}

#[cfg(windows)]
static HOST_SCHEDULER: OnceLock<Option<HypervisorScheduler>> = OnceLock::new();

#[cfg(windows)]
fn host_scheduler() -> Option<HypervisorScheduler> {
    *HOST_SCHEDULER.get_or_init(read_host_scheduler)
}

#[cfg(windows)]
fn read_host_scheduler() -> Option<HypervisorScheduler> {
    HypervisorScheduler::from_u8(nt::hypervisor_scheduler_type()?)
}

#[cfg(windows)]
enum State {
    Off,
    Unsupported,
    Active(Active),
}

#[cfg(windows)]
struct Active {
    query: Query,
    buf: AlignedBuf,
    total: PDH_HCOUNTER,
    hypervisor: Option<PDH_HCOUNTER>,
}

#[cfg(windows)]
pub(crate) struct HypervisorCpuSampler {
    state: State,
}

#[cfg(windows)]
impl HypervisorCpuSampler {
    pub fn new() -> Self {
        Self {
            state: State::Off,
        }
    }

    fn try_open(&mut self) {
        self.state = State::Unsupported;
        let Some(scheduler) = host_scheduler() else {
            return;
        };
        if !scheduler.uses_physical_counters() {
            return;
        }
        let Some(query) = Query::open() else {
            return;
        };
        let total = query.add(w!(
            r"\Hyper-V Hypervisor Logical Processor(*)\% Total Run Time"
        ));
        let Some(total) = total else {
            return;
        };
        let hypervisor = query.add(w!(
            r"\Hyper-V Hypervisor Logical Processor(*)\% Hypervisor Run Time"
        ));
        query.collect();
        self.state = State::Active(Active {
            query,
            buf: AlignedBuf::with_capacity(64 * 1024),
            total,
            hypervisor,
        });
    }

    /// PDH rate counter for physical logical processors; none on the root scheduler
    /// or when counters are unavailable.
    pub fn sample(&mut self, logical_cpus: u32) -> Option<CycleUsage> {
        if matches!(self.state, State::Off) {
            self.try_open();
        }
        let State::Active(active) = &mut self.state else {
            return None;
        };
        if logical_cpus == 0 || !active.query.collect() {
            return None;
        }
        let mut cores = vec![f32::NAN; logical_cpus as usize];
        let mut hv = vec![f32::NAN; logical_cpus as usize];
        let mut total = None;
        pdh::each(active.total, &mut active.buf, |name, value| {
            if name == "_Total" {
                total = valid_pct(value);
            } else if let Some(index) = parse_hv_lp_index(name)
                && index < cores.len()
                && let Some(busy) = valid_pct(value)
            {
                cores[index] = busy;
            }
        });
        if let Some(counter) = active.hypervisor {
            pdh::each(counter, &mut active.buf, |name, value| {
                if name == "_Total" {
                    return;
                }
                if let Some(index) = parse_hv_lp_index(name)
                    && index < hv.len()
                    && let Some(run) = valid_pct(value)
                {
                    hv[index] = run;
                }
            });
        }
        let count = logical_cpus as usize;
        if cores.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let aggregate = total.or_else(|| {
            let sum: f64 = cores.iter().map(|v| f64::from(*v)).sum();
            valid_pct(sum / count as f64)
        })?;
        let cores_kernel = hv.iter().all(|v| v.is_finite()).then(|| {
            hv.iter()
                .zip(&cores)
                .map(|(&hypervisor, &busy)| hypervisor.min(busy))
                .collect::<Vec<_>>()
        });
        Some(CycleUsage {
            total: aggregate,
            cores,
            cores_kernel,
        })
    }
}

#[cfg(windows)]
fn valid_pct(value: f64) -> Option<f32> {
    (value.is_finite() && (0.0..=100.01).contains(&value))
        .then_some(value.clamp(0., 100.) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hv_lp_indices_align_with_two_processor_groups() {
        // Group 0 processors 0..63 then group 1 processors 0..63 map to Hv LP 0..127.
        for group in 0..2u16 {
            for processor in 0..64u8 {
                let flat = group as usize * 64 + processor as usize;
                assert_eq!(parse_hv_lp_index(&format!("Hv LP {flat}")), Some(flat));
            }
        }
    }

    #[test]
    fn hv_lp_names_map_to_global_logical_indices() {
        assert_eq!(parse_hv_lp_index("Hv LP 0"), Some(0));
        assert_eq!(parse_hv_lp_index("Hv LP 127"), Some(127));
        assert_eq!(parse_hv_lp_index("Hv LP  64"), Some(64));
        assert_eq!(parse_hv_lp_index("_Total"), None);
        assert_eq!(parse_hv_lp_index("0,1"), None);
        assert_eq!(parse_hv_lp_index("Hv LP x"), None);
    }

    #[test]
    fn hypervisor_scheduler_kinds() {
        assert!(HypervisorScheduler::Classic.uses_physical_counters());
        assert!(HypervisorScheduler::Core.uses_physical_counters());
        assert!(!HypervisorScheduler::Root.uses_physical_counters());
        assert_eq!(HypervisorScheduler::from_u8(2), Some(HypervisorScheduler::Classic));
        assert_eq!(HypervisorScheduler::from_u8(9), None);
    }
}