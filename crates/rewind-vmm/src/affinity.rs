//! Host CPU affinity helpers for pinning exploration workers to distinct cores.
//!
//! Respects the process's existing Linux cpuset (`sched_getaffinity`) so
//! pinning stays within cgroup / container / VM limits. On non-Linux hosts
//! these helpers are harmless no-ops.

/// Returns whether worker CPU pinning is enabled (defaults to `true`; disable
/// with `REWIND_CLUSTER_PIN=0`).
pub fn pin_enabled() -> bool {
    !matches!(
        std::env::var("REWIND_CLUSTER_PIN").as_deref(),
        Ok("0" | "false" | "no" | "off")
    )
}

/// Returns the sorted list of host CPU IDs currently allowed for this thread
/// (respecting Linux cpusets / `taskset`). Empty on non-Linux platforms.
pub fn allowed_cpus() -> Vec<usize> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `cpu_set_t` is a plain C bitset initialized via `CPU_ZERO`
        // and populated by `sched_getaffinity` for the calling thread (pid 0).
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return Vec::new();
            }
            let max_cpus = size_of::<libc::cpu_set_t>() * 8;
            let mut cpus = Vec::new();
            for cpu in 0..max_cpus {
                if libc::CPU_ISSET(cpu, &set) {
                    cpus.push(cpu);
                }
            }
            cpus
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Pins the calling thread (and any child processes it subsequently spawns on
/// Linux) to host CPU `cpu`. Returns `true` if affinity was applied.
pub fn pin_current_thread(cpu: usize) -> bool {
    #[cfg(target_os = "linux")]
    {
        let max_cpus = size_of::<libc::cpu_set_t>() * 8;
        if cpu >= max_cpus {
            return false;
        }
        // SAFETY: `cpu_set_t` is initialized via `CPU_ZERO`/`CPU_SET` with
        // bounds-checked `cpu`, then passed to `sched_setaffinity` for pid 0.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set) == 0
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cpu;
        false
    }
}
