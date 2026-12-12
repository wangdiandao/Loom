use std::time::{Duration, Instant};

use loom_pal_api::{
    FastSystemSampler, PerfSampleScratch, ProcessSampleScratch, SlowMetadataProber, SystemOperator,
};
use loom_types::{ProcessArch, ProcessKey};

use super::*;

/// Runs a warm-path operation `iters` times and returns `(min, median, max)` durations.
///
/// Using the minimum over multiple warm iterations keeps budget assertions strict against real
/// algorithmic regressions (which slow down every iteration) while making them resilient to
/// transient OS scheduler preemption or shared-VM I/O spikes on CI runners.
fn measure_warm_latencies<F>(iters: usize, mut f: F) -> (Duration, Duration, Duration)
where
    F: FnMut(),
{
    assert!(iters > 0);
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        f();
        samples.push(start.elapsed());
    }
    samples.sort_unstable();
    let min = samples[0];
    let median = samples[samples.len() / 2];
    let max = samples[samples.len() - 1];
    (min, median, max)
}

#[test]
fn fast_sampler_captures_current_process_and_reuses_scratch_within_budget() {
    let backend = WindowsBackend::initialize().expect("WindowsBackend::initialize");
    let mut sampler = backend.create_fast_sampler().expect("create_fast_sampler");

    // Pre-size scratch generously so warm ticks perform zero scratch reallocations.
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(1024, 64 * 1024);

    // Cold sample warms internal kernel buffers and establishes CPU counter baseline.
    let ts1 = sampler
        .sample_processes(&mut scratch)
        .expect("first sample_processes");
    assert!(ts1.as_raw() > 0);
    assert!(!scratch.samples.is_empty());

    let samples_cap_after_first = scratch.samples.capacity();
    let strings_cap_after_first = scratch.string_buf.capacity();

    // Warm samples: measure wall-clock latency across 5 iterations and assert zero scratch reallocation.
    let mut ts_last = ts1;
    let (min_elapsed, median_elapsed, max_elapsed) = measure_warm_latencies(5, || {
        let ts = sampler
            .sample_processes(&mut scratch)
            .expect("warm sample_processes");
        assert!(ts >= ts_last);
        ts_last = ts;
        assert_eq!(
            scratch.samples.capacity(),
            samples_cap_after_first,
            "scratch.samples unexpectedly reallocated on warm tick"
        );
        assert_eq!(
            scratch.string_buf.capacity(),
            strings_cap_after_first,
            "scratch.string_buf unexpectedly reallocated on warm tick"
        );
    });
    eprintln!(
        "[loom-pal-windows] warm sample_processes (5 iters, {} processes): min={:.3} ms, median={:.3} ms, max={:.3} ms",
        scratch.samples.len(),
        min_elapsed.as_secs_f64() * 1000.0,
        median_elapsed.as_secs_f64() * 1000.0,
        max_elapsed.as_secs_f64() * 1000.0,
    );

    #[cfg(debug_assertions)]
    const WARM_BUDGET: Duration = Duration::from_millis(25);
    #[cfg(not(debug_assertions))]
    const WARM_BUDGET: Duration = Duration::from_millis(10);

    assert!(
        min_elapsed < WARM_BUDGET,
        "warm fast-lane scan best-of-5 exceeded {:?} budget: min={min_elapsed:?}, median={median_elapsed:?}, max={max_elapsed:?}",
        WARM_BUDGET
    );

    let my_pid = std::process::id();
    let me = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current test process must appear in snapshot");

    let name = scratch.str_slice(me.name_offset, me.name_len);
    assert!(
        !name.is_empty(),
        "current process image name must be non-empty"
    );
    assert!(
        me.key.create_time_100ns > 0,
        "current process must have non-zero create_time_100ns"
    );
    assert!(
        me.working_set_bytes > 0,
        "current process must have non-zero working_set_bytes"
    );
    assert!(
        me.commit_bytes > 0,
        "current process must have non-zero commit_bytes"
    );
    assert!(scratch.perf.mem_total_bytes > 0);
    assert!(scratch.perf.logical_cpu_count >= 1);
    assert!(scratch.perf.uptime_secs > 0);
}

#[test]
fn fast_sampler_performance_captures_per_core_and_memory_counters() {
    let mut sampler = WindowsFastSampler::new();
    let mut perf = PerfSampleScratch::new();

    let ts1 = sampler
        .sample_performance(&mut perf)
        .expect("baseline sample_performance");
    assert!(ts1.as_raw() > 0);
    assert!(perf.sample.mem_total_bytes > 0);
    assert!(perf.sample.mem_used_bytes > 0);
    assert!(perf.sample.logical_cpu_count >= 1);
    assert_eq!(
        perf.per_core_permille.len(),
        perf.sample.logical_cpu_count as usize
    );

    let cap = perf.per_core_permille.capacity();
    std::thread::sleep(Duration::from_millis(15));

    let ts2 = sampler
        .sample_performance(&mut perf)
        .expect("delta sample_performance");
    assert!(ts2 >= ts1);
    assert_eq!(perf.per_core_permille.capacity(), cap);
    assert!(perf.sample.cpu_total_permille <= 1000);
    assert!(perf.sample.cpu_kernel_permille <= 1000);
    assert!(perf.per_core_permille.iter().all(|&v| v <= 1000));
}

#[test]
fn slow_prober_probes_current_process_and_enforces_identity_check() {
    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let my_pid = std::process::id();
    let my_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current process in fast sample")
        .key;

    let prober = WindowsSlowProber::new();
    let meta = prober
        .probe_process(my_key)
        .expect("probe_process on current process must succeed");

    assert_eq!(meta.key, my_key);
    let exe_path = meta
        .exe_path
        .as_deref()
        .expect("current process exe_path must be present");
    assert!(!exe_path.is_empty());
    assert!(
        meta.command_line.is_some(),
        "current process command_line should be readable via ProcessCommandLineInformation"
    );
    assert_ne!(
        meta.arch,
        ProcessArch::Unknown,
        "current process arch must resolve via IsWow64Process2"
    );
    assert!(
        meta.user_name.as_deref().is_some_and(|u| !u.is_empty()),
        "current process user_name must resolve via LookupAccountSidW"
    );

    // Passing a mismatched create_time_100ns MUST return ProcessIdentityMismatch.
    let wrong_key = ProcessKey::new(my_pid, my_key.create_time_100ns.wrapping_add(12345));
    let err = prober
        .probe_process(wrong_key)
        .expect_err("wrong create_time_100ns must fail identity check");
    assert!(
        matches!(err, PalError::ProcessIdentityMismatch(k) if k == wrong_key),
        "expected ProcessIdentityMismatch, got {err:?}"
    );
}

#[test]
fn slow_prober_extracts_current_exe_asset_and_bypasses_unc() {
    let prober = WindowsSlowProber::new();
    let current_exe = std::env::current_exe().expect("std::env::current_exe");
    let exe_str = current_exe.to_string_lossy();

    let asset = prober
        .probe_exe_asset(&exe_str)
        .expect("probe_exe_asset on current_exe must succeed");
    assert_eq!(asset.normalized_path.as_ref(), exe_str.as_ref());
    assert!(!asset.is_network_path);
    let expected_dim = slow_prober::target_icon_dim();
    let expected_len = usize::from(expected_dim) * usize::from(expected_dim) * 4;
    if let Some(icon) = &asset.icon {
        assert_eq!(icon.width, expected_dim);
        assert_eq!(icon.height, expected_dim);
        assert_eq!(icon.rgba.len(), expected_len);
    }

    // Also verify PE VersionInfo + DPI-matched RGBA8 icon extraction against a standard Windows binary.
    let system_cmd = std::path::Path::new(r"C:\Windows\System32\cmd.exe");
    if system_cmd.exists() {
        let cmd_asset = prober
            .probe_exe_asset(r"C:\Windows\System32\cmd.exe")
            .expect("probe_exe_asset on cmd.exe must succeed");
        assert!(!cmd_asset.is_network_path);
        assert!(
            cmd_asset.publisher.is_some(),
            "cmd.exe should expose PE CompanyName"
        );
        assert!(
            cmd_asset.file_description.is_some(),
            "cmd.exe should expose PE FileDescription"
        );
        let icon = cmd_asset
            .icon
            .as_ref()
            .expect("cmd.exe should produce a DPI-matched RGBA8 icon");
        assert_eq!(icon.width, expected_dim);
        assert_eq!(icon.height, expected_dim);
        assert_eq!(icon.rgba.len(), expected_len);
    }

    // UNC path must bypass disk reads immediately and report is_network_path = true.
    let unc_asset = prober
        .probe_exe_asset(r"\\nonexistent-server\nonexistent-share\demo.exe")
        .expect("UNC probe must bypass network I/O cleanly");
    assert!(unc_asset.is_network_path);
    assert!(unc_asset.publisher.is_none());
    assert!(unc_asset.file_description.is_none());
}

#[test]
fn system_operator_queries_host_info_and_verifies_process_identity() {
    let op = WindowsSystemOperator::new();
    assert!(op.logical_cpu_count() >= 1);
    // Just verify `is_elevated` executes cleanly without panicking.
    let _elevated = op.is_elevated();

    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let my_pid = std::process::id();
    let my_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current process")
        .key;

    let affinity = op.get_affinity(my_key).expect("get_affinity on self");
    assert!(!affinity.is_empty());
    assert_eq!(affinity.logical_cpu_count, op.logical_cpu_count());

    // Attempting to terminate self with a wrong create_time MUST fail with ProcessIdentityMismatch
    // BEFORE calling TerminateProcess!
    let bad_key = ProcessKey::new(my_pid, my_key.create_time_100ns.wrapping_add(999));
    let err = op
        .terminate_process(bad_key)
        .expect_err("terminate_process with wrong create_time must fail");
    assert!(matches!(err, PalError::ProcessIdentityMismatch(k) if k == bad_key));
}

#[test]
fn slow_prober_reads_efficiency_mode_and_elevation_on_current_process() {
    let op = WindowsSystemOperator::new();
    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let my_pid = std::process::id();
    let my_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current process in fast sample")
        .key;

    let prober = WindowsSlowProber::new();
    let meta = prober
        .probe_process(my_key)
        .expect("probe_process on current process");

    assert_eq!(
        meta.is_elevated,
        op.is_elevated(),
        "SlowProber TokenElevation must match SystemOperator::is_elevated for self"
    );
    // Verify efficiency_mode field is cleanly populated without panicking.
    let _eco = meta.efficiency_mode;
}

#[test]
fn system_operator_rejects_empty_affinity_and_protects_kernel_processes() {
    let op = WindowsSystemOperator::new();
    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let my_pid = std::process::id();
    let my_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current process")
        .key;

    let empty_mask = loom_types::CpuAffinityMask::empty(op.logical_cpu_count());
    let err = op
        .set_affinity(my_key, &empty_mask)
        .expect_err("empty CPU affinity mask must be rejected");
    assert!(
        matches!(err, PalError::InvalidArgument(_)),
        "expected PalError::InvalidArgument, got {err:?}"
    );

    // PID 0 (System Idle) and PID 4 (System) must be gracefully rejected without panicking.
    for kernel_pid in [0u32, 4u32] {
        let key = scratch
            .samples
            .iter()
            .find(|s| s.key.pid == kernel_pid)
            .map_or_else(|| ProcessKey::new(kernel_pid, 0), |s| s.key);
        let eco_err = op
            .set_efficiency_mode(key, true)
            .expect_err("kernel process EcoQoS toggle must be rejected");
        assert!(
            matches!(
                eco_err,
                PalError::Unsupported(_) | PalError::ElevationRequired
            ),
            "unexpected error for PID {kernel_pid}: {eco_err:?}"
        );
    }
}

#[test]
fn child_process_priority_efficiency_mode_and_terminate_lifecycle() {
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    // Spawn a harmless, silent child process that waits ~30s without requiring stdin.
    let child = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn harmless ping child process");
    let child_pid = child.id();
    let mut guard = ChildGuard(Some(child));

    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);

    // Locate child ProcessKey from WindowsFastSampler.
    let deadline = Instant::now() + Duration::from_secs(2);
    let child_key = loop {
        fast.sample_processes(&mut scratch)
            .expect("sample_processes");
        if let Some(sample) = scratch.samples.iter().find(|s| s.key.pid == child_pid) {
            break sample.key;
        }
        assert!(
            Instant::now() < deadline,
            "spawned child PID {child_pid} did not appear in fast sample"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    let op = WindowsSystemOperator::new();
    let prober = WindowsSlowProber::new();

    // 1. Verify set_priority succeeds and is reflected in fast sample.
    op.set_priority(child_key, loom_types::ProcessPriority::BelowNormal)
        .expect("set_priority(BelowNormal) on child");
    fast.sample_processes(&mut scratch)
        .expect("sample_processes after set_priority");
    let after_prio = scratch
        .samples
        .iter()
        .find(|s| s.key == child_key)
        .expect("child process still alive after set_priority");
    assert_eq!(
        after_prio.priority,
        loom_types::ProcessPriority::BelowNormal
    );

    // 2. Verify set_efficiency_mode(true) -> probe_process sees efficiency_mode == true
    //    -> set_efficiency_mode(false) -> probe_process sees efficiency_mode == false.
    op.set_efficiency_mode(child_key, true)
        .expect("set_efficiency_mode(true) on child");
    let meta_on = prober
        .probe_process(child_key)
        .expect("probe_process after enabling EcoQoS");
    assert!(
        meta_on.efficiency_mode,
        "probe_process must report efficiency_mode == true after set_efficiency_mode(true)"
    );

    op.set_efficiency_mode(child_key, false)
        .expect("set_efficiency_mode(false) on child");
    let meta_off = prober
        .probe_process(child_key)
        .expect("probe_process after disabling EcoQoS");
    assert!(
        !meta_off.efficiency_mode,
        "probe_process must report efficiency_mode == false after set_efficiency_mode(false)"
    );

    // 3. Verify suspend_process / resume_process lifecycle on child process and guard rails.
    op.suspend_process(child_key)
        .expect("suspend_process on child");
    op.resume_process(child_key)
        .expect("resume_process on child");

    // Self-PID and kernel PIDs 0/4 must be refused cleanly.
    let my_pid = std::process::id();
    assert!(matches!(
        op.suspend_process(ProcessKey::new(my_pid, 0)),
        Err(PalError::Unsupported(_))
    ));
    assert!(matches!(
        op.suspend_process(ProcessKey::new(4, 0)),
        Err(PalError::Unsupported(_))
    ));

    // 4. Verify terminate_process kills the child cleanly.
    op.terminate_process(child_key)
        .expect("terminate_process on child");
    let status = guard
        .0
        .as_mut()
        .expect("child handle")
        .wait()
        .expect("wait on terminated child");
    guard.0 = None;
    assert!(!status.success(), "terminated child should exit non-zero");
}

#[test]
fn windows_backend_advertises_platform_capabilities_and_kernel_process_flags() {
    use loom_types::{ProcessCategory, ProcessStatusFlags};

    assert_eq!(WindowsBackend::PLATFORM, PlatformProfile::WINDOWS);
    assert!(WindowsBackend::CAPABILITIES.contains(
        CapabilityFlags::ECO_MODE
            | CapabilityFlags::CPU_AFFINITY
            | CapabilityFlags::PROCESS_PRIORITY
            | CapabilityFlags::UAC_VIRTUALIZATION
            | CapabilityFlags::WAIT_CHAIN
            | CapabilityFlags::MINIDUMP
            | CapabilityFlags::SERVICES
            | CapabilityFlags::STARTUP_APPS
            | CapabilityFlags::USER_SESSIONS
            | CapabilityFlags::APP_HISTORY
            | CapabilityFlags::ELEVATION_RELAUNCH
            | CapabilityFlags::ALWAYS_ON_TOP
            | CapabilityFlags::DEBUGGER_ATTACH
            | CapabilityFlags::GLOBAL_HOTKEY
            | CapabilityFlags::SUSPEND_RESUME
            | CapabilityFlags::FILE_LOCKS
            | CapabilityFlags::PROCESS_SOCKETS
            | CapabilityFlags::ELEVATED_PROCESS_NET
            | CapabilityFlags::LAUNCH_AT_STARTUP
            | CapabilityFlags::WINDOW_PICKER
            | CapabilityFlags::IO_PAGE_PRIORITY
            | CapabilityFlags::FORCE_CLOSE_HANDLE
            | CapabilityFlags::TCP_DISCONNECT
            | CapabilityFlags::PROCESS_INSPECTOR
            | CapabilityFlags::MEMORY_PURGE
            | CapabilityFlags::TRAY_MINI_GRAPH
            | CapabilityFlags::SIGNATURE_VERIFY
    ));

    // Own-process window host helpers must safely no-op in a headless test binary.
    assert!(!WindowsBackend::is_main_window_minimized());
    WindowsBackend::set_main_window_always_on_top(false);
    WindowsBackend::restore_and_focus_main_window();

    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    if let Some(idle) = scratch.samples.iter().find(|s| s.key.pid == 0) {
        assert_eq!(idle.category, ProcessCategory::System);
        assert!(idle.status.contains(
            ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL
        ));
    }
    if let Some(sys) = scratch.samples.iter().find(|s| s.key.pid == 4) {
        assert_eq!(sys.category, ProcessCategory::System);
        assert!(sys.status.contains(
            ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL
        ));
        assert!(!sys.status.contains(ProcessStatusFlags::SYSTEM_IDLE));
    }
}

#[test]
fn windows_hardware_static_info_and_disk_probe_with_circuit_breaker() {
    let prober = WindowsSlowProber::new();

    // 1. Static CPU & SMBIOS memory metadata.
    let hw = prober
        .probe_hardware_static_info()
        .expect("probe_hardware_static_info");
    eprintln!(
        "[loom-pal-windows] CPU: '{}' ({} sockets, {} physical / {} logical, base={} MHz, L1={}K, L2={}K, L3={}K, virt={:?})",
        hw.cpu.brand_name,
        hw.cpu.sockets,
        hw.cpu.physical_cores,
        hw.cpu.logical_processors,
        hw.cpu.base_freq_mhz,
        hw.cpu.l1_cache_bytes / 1024,
        hw.cpu.l2_cache_bytes / 1024,
        hw.cpu.l3_cache_bytes / 1024,
        hw.cpu.virtualization_enabled,
    );
    eprintln!(
        "[loom-pal-windows] Memory SMBIOS: speed={:?} MT/s, slots={:?}/{:?}, form={:?}, hw_reserved={} MiB",
        hw.memory.speed_mt_s,
        hw.memory.slots_used,
        hw.memory.slots_total,
        hw.memory.form_factor,
        hw.memory.hardware_reserved_bytes / (1024 * 1024),
    );
    assert!(hw.cpu.sockets >= 1);
    assert!(hw.cpu.physical_cores >= 1);
    assert!(hw.cpu.logical_processors >= hw.cpu.physical_cores);
    assert!(
        !hw.cpu.brand_name.is_empty(),
        "CPU brand name should be populated from registry"
    );

    // 2. Physical disk IOCTL probe (baseline + delta).
    let disks1 = prober
        .probe_disk_performance()
        .expect("baseline probe_disk_performance");
    eprintln!(
        "[loom-pal-windows] disks detected: {} ({:?})",
        disks1.len(),
        disks1
            .iter()
            .map(|d| (
                d.index,
                d.model.as_ref(),
                d.media_type,
                d.drive_letters.as_ref(),
                d.capacity_bytes / (1024 * 1024 * 1024)
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        !disks1.is_empty(),
        "Windows host should report at least one physical disk"
    );
    for d in &disks1 {
        assert!(!d.model.is_empty());
        assert!(d.active_time_permille <= 1000);
        assert!(!d.circuit_open);
    }

    std::thread::sleep(Duration::from_millis(20));
    let disks2 = prober
        .probe_disk_performance()
        .expect("delta probe_disk_performance");
    assert_eq!(disks2.len(), disks1.len());
    for d in &disks2 {
        assert!(d.active_time_permille <= 1000);
    }

    // 3. Trip circuit breaker for disk:0 -> subsequent probe skips IOCTLs and sets circuit_open=true.
    let first_idx = disks1[0].index;
    prober.circuit_breaker().trip(&format!("disk:{first_idx}"));
    let disks3 = prober
        .probe_disk_performance()
        .expect("circuit-open probe_disk_performance");
    let tripped = disks3
        .iter()
        .find(|d| d.index == first_idx)
        .expect("tripped disk should still emit cached static entry");
    assert!(
        tripped.circuit_open,
        "tripped disk circuit breaker must emit circuit_open=true"
    );
    assert_eq!(tripped.model, disks1[0].model);
    assert_eq!(tripped.read_bytes_per_sec, 0);
    assert_eq!(tripped.write_bytes_per_sec, 0);
}

#[test]
fn fast_sampler_performance_captures_freq_memory_list_network_and_gpu_within_budget() {
    let mut sampler = WindowsFastSampler::new();
    let mut perf = PerfSampleScratch::new();

    // Cold sample initializes DXGI/D3DKMT adapter cache and delta baselines.
    sampler
        .sample_performance(&mut perf)
        .expect("cold sample_performance");
    std::thread::sleep(Duration::from_millis(25));

    let (min_elapsed, median_elapsed, max_elapsed) = measure_warm_latencies(5, || {
        sampler
            .sample_performance(&mut perf)
            .expect("warm sample_performance");
    });
    eprintln!(
        "[loom-pal-windows] warm sample_performance (5 iters): min={:.3} ms, median={:.3} ms, max={:.3} ms | freq={} / {} MHz | mem mod={}M standby={}M free={}M | nets={} | gpus={}",
        min_elapsed.as_secs_f64() * 1000.0,
        median_elapsed.as_secs_f64() * 1000.0,
        max_elapsed.as_secs_f64() * 1000.0,
        perf.sample.cpu_freq_mhz,
        perf.sample.cpu_base_freq_mhz,
        perf.sample.mem_modified_bytes / (1024 * 1024),
        perf.sample.mem_standby_bytes / (1024 * 1024),
        perf.sample.mem_free_bytes / (1024 * 1024),
        perf.networks.len(),
        perf.gpus.len(),
    );

    assert!(perf.sample.mem_total_bytes > 0);
    assert!(
        perf.sample.mem_standby_bytes + perf.sample.mem_free_bytes > 0,
        "memory list composition should populate standby/free bytes"
    );
    for net in &perf.networks {
        assert_ne!(net.luid, 0);
        assert!(!net.name.is_empty());
    }
    for gpu in &perf.gpus {
        assert!(!gpu.name.is_empty());
        assert!(gpu.util_permille <= 1000);
        for eng in &gpu.engines {
            assert!(!eng.name.is_empty());
            assert!(eng.util_permille <= 1000);
        }
        eprintln!(
            "  GPU {}: '{}' | util={:.1}% | vram={}/{} MiB | shared={}/{} MiB | temp={:?}C | drv={:?} | dx={:?} | pci={:?} | engines={}",
            gpu.index,
            gpu.name,
            f32::from(gpu.util_permille) / 10.0,
            gpu.dedicated_used_bytes / (1024 * 1024),
            gpu.dedicated_total_bytes / (1024 * 1024),
            gpu.shared_used_bytes / (1024 * 1024),
            gpu.shared_total_bytes / (1024 * 1024),
            gpu.temperature_celsius,
            gpu.driver_version,
            gpu.directx_version,
            gpu.pci_location,
            gpu.engines.len(),
        );
    }

    #[cfg(debug_assertions)]
    const PERF_BUDGET: Duration = Duration::from_millis(50);
    #[cfg(not(debug_assertions))]
    const PERF_BUDGET: Duration = Duration::from_millis(20);
    assert!(
        min_elapsed < PERF_BUDGET,
        "warm sample_performance best-of-5 exceeded {:?} budget: min={min_elapsed:?}, median={median_elapsed:?}, max={max_elapsed:?}",
        PERF_BUDGET
    );
}

#[test]
fn windows_services_startup_users_and_app_history_live_probe() {
    use loom_pal_api::{AppHistoryReader, ServiceManager, SessionManager, StartupManager};
    use loom_types::ServiceState;

    let backend = WindowsBackend::initialize().expect("WindowsBackend::initialize");

    // 1. Services: cold + warm SCM enumeration.
    let cold_start = Instant::now();
    let services = backend
        .service_manager()
        .list_services()
        .expect("list_services");
    let cold_elapsed = cold_start.elapsed();
    assert!(
        !services.is_empty(),
        "Windows SCM must report at least one service"
    );
    assert!(
        services.iter().any(|s| s.state == ServiceState::Running),
        "Windows host should have at least one running service"
    );
    let with_group = services.iter().filter(|s| s.group.is_some()).count();
    let with_desc = services.iter().filter(|s| s.description.is_some()).count();

    let (warm_min, warm_median, warm_max) = measure_warm_latencies(5, || {
        let services_warm = backend
            .service_manager()
            .list_services()
            .expect("warm list_services");
        assert!(!services_warm.is_empty());
    });
    assert!(
        warm_min < Duration::from_millis(50),
        "warm list_services best-of-5 exceeded 50 ms budget: min={warm_min:?}, median={warm_median:?}, max={warm_max:?}"
    );
    eprintln!(
        "[loom-pal-windows] services: {} total (groups={}, descs={}) | cold={:.2} ms | warm(5 iters): min={:.2} ms, median={:.2} ms, max={:.2} ms",
        services.len(),
        with_group,
        with_desc,
        cold_elapsed.as_secs_f64() * 1000.0,
        warm_min.as_secs_f64() * 1000.0,
        warm_median.as_secs_f64() * 1000.0,
        warm_max.as_secs_f64() * 1000.0,
    );

    // 2. Startup apps: BIOS time + Run/Folder/UWP entries.
    let (bios_ms, startup_entries) = backend
        .startup_manager()
        .list_startup_entries()
        .expect("list_startup_entries");
    for entry in &startup_entries {
        assert!(!entry.id.is_empty());
        assert!(!entry.name.is_empty());
    }
    eprintln!(
        "[loom-pal-windows] startup: {} entries | last_bios_time_ms={:?}",
        startup_entries.len(),
        bios_ms,
    );

    // 3. User sessions: WTS active/disconnected sessions.
    let sessions = backend
        .session_manager()
        .list_sessions()
        .expect("list_sessions");
    for s in &sessions {
        assert!(!s.user_name.is_empty());
    }
    eprintln!(
        "[loom-pal-windows] sessions: {} user sessions ({:?})",
        sessions.len(),
        sessions
            .iter()
            .map(|s| (s.session_id, s.user_name.as_ref(), s.state))
            .collect::<Vec<_>>(),
    );

    // 4. App history reader (isolated temp store so test doesn't touch real %LOCALAPPDATA%).
    let tmp_dir =
        std::env::temp_dir().join(format!("loom-pal-win-live-history-{}", std::process::id()));
    let tmp_reader = WindowsAppHistoryReader::with_path(tmp_dir.join("app_history.dat"));
    let (since, items) = tmp_reader.read_history().expect("read_history");
    assert!(since.is_some());
    assert!(items.is_empty());
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn analyze_wait_chain_on_current_process_succeeds_without_panicking() {
    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let my_pid = std::process::id();
    let my_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == my_pid)
        .expect("current process in fast sample")
        .key;

    let op = WindowsSystemOperator::new();
    let chains = op
        .analyze_wait_chain(my_key)
        .expect("analyze_wait_chain on current process must succeed");
    eprintln!(
        "[loom-pal-windows] analyze_wait_chain(self PID {}): {} wait chain root(s)",
        my_pid,
        chains.len()
    );

    // Kernel processes (PID 0 / PID 4) must be gracefully rejected.
    for kpid in [0u32, 4u32] {
        let err = op
            .analyze_wait_chain(ProcessKey::new(kpid, 0))
            .expect_err("kernel PID wait chain must be rejected");
        assert!(matches!(err, PalError::Unsupported(_)));
    }
}

#[test]
fn write_minidump_writes_mdmp_magic_and_pre_cancel_leaves_no_file() {
    use std::io::Read as _;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::AtomicBool;

    let _dbghelp_lock = crate::diagnostics::lock_dbghelp_for_test();

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let child = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn harmless ping child process");
    let child_pid = child.id();
    let _guard = ChildGuard(Some(child));

    let mut fast = WindowsFastSampler::new();
    let mut scratch = ProcessSampleScratch::<()>::with_capacity(512, 32 * 1024);

    let deadline = Instant::now() + Duration::from_secs(2);
    let child_key = loop {
        fast.sample_processes(&mut scratch)
            .expect("sample_processes");
        if let Some(sample) = scratch.samples.iter().find(|s| s.key.pid == child_pid) {
            break sample.key;
        }
        assert!(
            Instant::now() < deadline,
            "spawned child PID {child_pid} did not appear in fast sample"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    let op = WindowsSystemOperator::new();
    let temp_dir = std::env::temp_dir().join(format!(
        "loom-minidump-test-{}-{}",
        std::process::id(),
        child_pid
    ));
    let dump_path = temp_dir.join(format!("ping_{child_pid}.DMP"));
    let cancelled_path = temp_dir.join(format!("ping_{child_pid}_cancelled.DMP"));

    // 1. Pre-cancelled dump must abort with `PalError::Cancelled` and leave no file behind.
    let pre_cancel = AtomicBool::new(true);
    let cancel_err = op
        .write_minidump(child_key, &cancelled_path, &pre_cancel)
        .expect_err("pre-cancelled minidump must return Cancelled");
    assert!(
        matches!(cancel_err, PalError::Cancelled),
        "expected PalError::Cancelled, got {cancel_err:?}"
    );
    assert!(
        !cancelled_path.exists(),
        "cancelled minidump must not leave a partial file behind"
    );

    // 2. Live dump on child must succeed and begin with the `MDMP` magic header.
    //    A freshly spawned child on a busy CI VM can briefly return
    //    `HRESULT_FROM_WIN32(ERROR_BAD_LENGTH)` (`0x80070018`) while its loader/PEB is still
    //    initializing; allow brief settle retries for that transient startup race.
    const HRESULT_ERROR_BAD_LENGTH: i32 = 0x8007_0018u32 as i32;
    let active_cancel = AtomicBool::new(false);
    let mut dump_result = Ok(());
    for attempt in 0..4u32 {
        dump_result = op.write_minidump(child_key, &dump_path, &active_cancel);
        match &dump_result {
            Ok(()) => break,
            Err(PalError::OsError { code, .. })
                if *code == HRESULT_ERROR_BAD_LENGTH && attempt < 3 =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    dump_result.expect("write_minidump on child must succeed");

    let mut magic = [0u8; 4];
    {
        let mut f = std::fs::File::open(&dump_path).expect("open created minidump");
        f.read_exact(&mut magic).expect("read MDMP magic header");
    }
    assert_eq!(&magic, b"MDMP", "minidump must start with MDMP magic bytes");

    // Clean up temporary dump artifacts immediately.
    let _ = std::fs::remove_file(&dump_path);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn elevated_slow_prober_resolves_service_accounts_or_skips_when_standard() {
    if !WindowsSystemOperator::new().is_elevated() {
        return;
    }

    let backend = WindowsBackend::initialize().expect("WindowsBackend::initialize");
    let mut fast = backend.create_fast_sampler().expect("create_fast_sampler");
    let prober = backend.create_slow_prober().expect("create_slow_prober");

    assert!(
        crate::handle::ensure_debug_privilege_enabled(),
        "elevated process should be able to activate SeDebugPrivilege"
    );

    let mut scratch = ProcessSampleScratch::default();
    fast.sample_processes(&mut scratch)
        .expect("sample_processes");

    let mut saw_local_service = false;
    let mut saw_network_service = false;
    let mut saw_system_service = false;

    for sample in &scratch.samples {
        let image_name = scratch.str_slice(sample.name_offset, sample.name_len);
        let is_target_service = image_name.eq_ignore_ascii_case("svchost.exe")
            || image_name.eq_ignore_ascii_case("services.exe")
            || image_name.eq_ignore_ascii_case("lsass.exe");
        if !is_target_service {
            continue;
        }

        let Ok(meta) = prober.probe_process(sample.key) else {
            continue;
        };
        let Some(user) = meta.user_name.as_deref() else {
            continue;
        };
        let upper = user.to_ascii_uppercase();
        if upper.ends_with("LOCAL SERVICE") && meta.exe_path.is_some() {
            saw_local_service = true;
        } else if upper.ends_with("NETWORK SERVICE") && meta.exe_path.is_some() {
            saw_network_service = true;
        } else if upper.ends_with("SYSTEM") && meta.exe_path.is_some() {
            saw_system_service = true;
        }
    }

    assert!(
        saw_local_service,
        "elevated prober must resolve LOCAL SERVICE account and exe_path on service processes"
    );
    assert!(
        saw_network_service,
        "elevated prober must resolve NETWORK SERVICE account and exe_path on service processes"
    );
    assert!(
        saw_system_service,
        "elevated prober must resolve SYSTEM account and exe_path on service/PPL processes"
    );
}
