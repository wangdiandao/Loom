use std::collections::HashMap;
use std::mem::{size_of, zeroed};
use std::ptr;

use loom_pal_api::ProcessSampleScratch;
use loom_types::{ProcessCategory, ProcessStatusFlags};
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_THREAD_INFORMATION;

use super::cpu_cycles::{
    CpuCycleAccountant, CpuSampleMetrics, NtSystemInterruptInformation,
    NtSystemProcessorPerformanceInformation,
};
use super::{
    NtProcessDiskCounters, NtSystemExtendedThreadInformation, NtSystemProcessInformation,
    NtSystemProcessInformationExtensionPrefix, THREAD_STATE_WAITING, WAIT_REASON_SUSPENDED,
    parse_raw_process_buffer,
};

fn perf_entry(idle: i64, kernel_only: i64, user: i64) -> NtSystemProcessorPerformanceInformation {
    NtSystemProcessorPerformanceInformation {
        idle_time: idle,
        kernel_time: idle + kernel_only,
        user_time: user,
        dpc_time: 0,
        interrupt_time: 0,
        interrupt_count: 0,
    }
}

fn perf_entry_with_intr(
    idle: i64,
    kernel_only: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupt_count: u32,
) -> NtSystemProcessorPerformanceInformation {
    NtSystemProcessorPerformanceInformation {
        idle_time: idle,
        kernel_time: idle + kernel_only,
        user_time: user,
        dpc_time: dpc,
        interrupt_time: interrupt,
        interrupt_count,
    }
}

#[test]
fn cpu_cycle_accountant_computes_idle_cycle_busy_and_kernel_split() {
    let mut acc = CpuCycleAccountant::with_capacity(2, 1);
    let qpc_freq = 10_000_000u64; // 10 MHz QPC
    let rate_hz = 2_000_000_000u64; // 2.0 GHz TSC/cycle rate
    let mut per_core = Vec::new();
    let mut per_core_kernel = Vec::new();

    // Cold sample establishes baseline and returns all zeros.
    let p0 = [perf_entry(0, 0, 0), perf_entry(0, 0, 0)];
    let c0 = [1_000_000_000u64, 1_000_000_000u64];
    assert_eq!(
        acc.compute_delta(
            &p0,
            None,
            Some(&c0),
            &[2],
            Some(0),
            qpc_freq,
            Some(&mut per_core),
            Some(&mut per_core_kernel),
        ),
        CpuSampleMetrics::default()
    );
    assert_eq!(per_core, vec![0, 0]);
    assert_eq!(per_core_kernel, vec![0, 0]);

    // Tick 1 (1.0s): core 0 is 100% idle (calibrates 2.0 GHz exact rate),
    // core 1 is 50% busy (50% idle cycles = 1.0e9), with half of busy time in kernel.
    let p1 = [
        perf_entry(10_000_000, 0, 0),
        perf_entry(5_000_000, 2_500_000, 2_500_000),
    ];
    let c1 = [c0[0] + rate_hz, c0[1] + rate_hz / 2];
    let m = acc.compute_delta(
        &p1,
        None,
        Some(&c1),
        &[2],
        Some(qpc_freq as i64),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );
    assert_eq!(per_core, vec![0, 500]);
    assert_eq!(per_core_kernel, vec![0, 250]);
    assert_eq!(m.cpu_total_permille, 250);
    assert_eq!(m.cpu_kernel_permille, 125);
}

#[test]
fn cpu_cycle_accountant_computes_interrupt_and_dpc_deltas_with_wraparound_guard() {
    let mut acc = CpuCycleAccountant::with_capacity(2, 1);
    let qpc_freq = 10_000_000u64; // 10 MHz

    // Cold baseline.
    let p0 = [
        perf_entry_with_intr(0, 0, 0, 0, 0, 1000),
        perf_entry_with_intr(0, 0, 0, 0, 0, 2000),
    ];
    let i0 = [
        NtSystemInterruptInformation {
            dpc_count: 500,
            ..Default::default()
        },
        NtSystemInterruptInformation {
            dpc_count: 700,
            ..Default::default()
        },
    ];
    assert_eq!(
        acc.compute_delta(&p0, Some(&i0), None, &[2], Some(0), qpc_freq, None, None),
        CpuSampleMetrics::default()
    );

    // Tick 1: 0.5 s elapsed (`qpc = 5_000_000`).
    // Each core has 5_000_000 (0.5 s) total time => 10_000_000 total across 2 cores.
    // InterruptTime delta = 300_000 + 200_000 = 500_000 => 50 permille (5.0%).
    // DpcTime delta = 150_000 + 50_000 = 200_000 => 20 permille (2.0%).
    // InterruptCount delta = 1500 + 1000 = 2500 over 0.5 s => 5000 interrupts/sec.
    // DpcCount delta = 400 + 600 = 1000 over 0.5 s => 2000 DPCs/sec.
    let p1 = [
        perf_entry_with_intr(4_000_000, 600_000, 400_000, 150_000, 300_000, 2500),
        perf_entry_with_intr(4_000_000, 500_000, 500_000, 50_000, 200_000, 3000),
    ];
    let i1 = [
        NtSystemInterruptInformation {
            dpc_count: 900,
            ..Default::default()
        },
        NtSystemInterruptInformation {
            dpc_count: 1300,
            ..Default::default()
        },
    ];
    let m1 = acc.compute_delta(
        &p1,
        Some(&i1),
        None,
        &[2],
        Some(5_000_000),
        qpc_freq,
        None,
        None,
    );
    assert_eq!(m1.cpu_interrupt_permille, 50);
    assert_eq!(m1.cpu_dpc_permille, 20);
    assert_eq!(m1.interrupts_per_sec, 5000);
    assert_eq!(m1.dpc_rate, 2000);

    // Tick 2: counter wraparound / decrease on core 0 (`interrupt_count` & `dpc_count` & times drop)
    // must be clamped to 0 via `checked_sub` without panicking or producing a u32::MAX spike.
    let p2 = [
        perf_entry_with_intr(9_000_000, 600_000, 400_000, 10, 10, 5),
        perf_entry_with_intr(9_000_000, 500_000, 500_000, 50_000, 200_000, 3500),
    ];
    let i2 = [
        NtSystemInterruptInformation {
            dpc_count: 10,
            ..Default::default()
        },
        NtSystemInterruptInformation {
            dpc_count: 1500,
            ..Default::default()
        },
    ];
    let m2 = acc.compute_delta(
        &p2,
        Some(&i2),
        None,
        &[2],
        Some(15_000_000), // 1.0 s since tick 1
        qpc_freq,
        None,
        None,
    );
    assert_eq!(m2.cpu_interrupt_permille, 0);
    assert_eq!(m2.cpu_dpc_permille, 0);
    assert_eq!(m2.interrupts_per_sec, 500);
    assert_eq!(m2.dpc_rate, 200);
}

#[test]
fn cpu_cycle_accountant_falls_back_cleanly_on_anomaly_or_missing_cycles() {
    let mut acc = CpuCycleAccountant::with_capacity(2, 1);
    let qpc_freq = 10_000_000u64;
    let mut per_core = Vec::new();
    let mut per_core_kernel = Vec::new();

    let p0 = [perf_entry(0, 0, 0), perf_entry(0, 0, 0)];
    let c0 = [5_000_000_000u64, 5_000_000_000u64];
    assert_eq!(
        acc.compute_delta(
            &p0,
            None,
            Some(&c0),
            &[2],
            Some(0),
            qpc_freq,
            Some(&mut per_core),
            Some(&mut per_core_kernel),
        ),
        CpuSampleMetrics::default()
    );

    // Counter underflow (idle cycles drop below previous): must fall back to
    // SystemProcessorPerformanceInformation (core 0 = 20% busy/10% kernel, core 1 = 60% busy/10% kernel => 40% total, 10% kernel).
    let p1 = [
        perf_entry(8_000_000, 1_000_000, 1_000_000),
        perf_entry(4_000_000, 1_000_000, 5_000_000),
    ];
    let c1_underflow = [100u64, 100u64];
    let m1 = acc.compute_delta(
        &p1,
        None,
        Some(&c1_underflow),
        &[2],
        Some(qpc_freq as i64),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );
    assert_eq!(per_core, vec![200, 600]);
    assert_eq!(per_core_kernel, vec![100, 100]);
    assert_eq!(m1.cpu_total_permille, 400);
    assert_eq!(m1.cpu_kernel_permille, 100);

    // Missing idle cycles (`None`) also falls back cleanly (cumulative counters:
    // core 0: +10M idle, 0 busy -> 0%; core 1: +5M idle, +2M kernel, +3M user -> 50% busy, 20% kernel).
    let p2 = [
        perf_entry(18_000_000, 1_000_000, 1_000_000),
        perf_entry(9_000_000, 3_000_000, 8_000_000),
    ];
    let m2 = acc.compute_delta(
        &p2,
        None,
        None,
        &[2],
        Some((qpc_freq * 2) as i64),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );
    assert_eq!(per_core, vec![0, 500]);
    assert_eq!(per_core_kernel, vec![0, 200]);
    assert_eq!(m2.cpu_total_permille, 250);
    assert_eq!(m2.cpu_kernel_permille, 100);
}

#[test]
fn cpu_cycle_accountant_supports_multiple_processor_groups() {
    let mut acc = CpuCycleAccountant::with_capacity(2, 2);
    let qpc_freq = 10_000_000u64;
    let mut per_core = Vec::new();
    let mut per_core_kernel = Vec::new();

    let p0 = [perf_entry(0, 0, 0), perf_entry(0, 0, 0)];
    let c0 = [0u64, 0u64];
    acc.compute_delta(
        &p0,
        None,
        Some(&c0),
        &[1, 1],
        Some(0),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );

    // Group 0 runs at 3.0 GHz (idle), Group 1 runs at 2.0 GHz (idle) -> calibrate both groups.
    let p1 = [perf_entry(10_000_000, 0, 0), perf_entry(10_000_000, 0, 0)];
    let c1 = [3_000_000_000u64, 2_000_000_000u64];
    let m1 = acc.compute_delta(
        &p1,
        None,
        Some(&c1),
        &[1, 1],
        Some(qpc_freq as i64),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );
    assert_eq!(m1.cpu_total_permille, 0);
    assert_eq!(per_core, vec![0, 0]);
    assert_eq!(per_core_kernel, vec![0, 0]);

    // Tick 2: Group 0 is 40% busy (1.8e9 idle, 1/4 kernel -> 10%), Group 1 is 20% busy (1.6e9 idle, 1/4 kernel -> 5%).
    let p2 = [
        perf_entry(16_000_000, 1_000_000, 3_000_000),
        perf_entry(18_000_000, 500_000, 1_500_000),
    ];
    let c2 = [c1[0] + 1_800_000_000, c1[1] + 1_600_000_000];
    let m2 = acc.compute_delta(
        &p2,
        None,
        Some(&c2),
        &[1, 1],
        Some((qpc_freq * 2) as i64),
        qpc_freq,
        Some(&mut per_core),
        Some(&mut per_core_kernel),
    );
    assert_eq!(per_core, vec![400, 200]);
    assert_eq!(per_core_kernel, vec![100, 50]);
    assert_eq!(m2.cpu_total_permille, 320); // (1.2e9 + 0.4e9) / (3.0e9 + 2.0e9) = 1.6 / 5.0 = 320 permille
    assert!(m2.cpu_kernel_permille <= m2.cpu_total_permille);
}

#[test]
fn parse_raw_process_buffer_handles_class_148_and_detects_layout_mismatch() {
    let hdr_size = size_of::<NtSystemProcessInformation>();
    let ext_thread_size = size_of::<NtSystemExtendedThreadInformation>();
    let ext_size = size_of::<NtSystemProcessInformationExtensionPrefix>();
    let name_utf16: Vec<u16> = "worker.exe".encode_utf16().collect();
    let name_bytes = name_utf16.len() * size_of::<u16>();

    // Entry 0: PID 1234 with 1 suspended extended thread + extension with MemCompression classification (3).
    let entry0_ext_off = (hdr_size + ext_thread_size).div_ceil(8) * 8;
    let entry0_name_off = entry0_ext_off + ext_size;
    let entry0_len = (entry0_name_off + name_bytes).div_ceil(8) * 8;

    // Entry 1: PID 5678 with 0 threads + normal classification (0), final entry (`next_entry_offset = 0`).
    let entry1_off = entry0_len;
    let entry1_ext_off = entry1_off + hdr_size;
    let total_len = entry1_ext_off + ext_size;

    let mut buf = vec![0u8; total_len];
    let base_ptr = buf.as_mut_ptr();

    // SAFETY: `buf` is sized specifically for these exact synthetic NT structs.
    unsafe {
        let mut p0: NtSystemProcessInformation = zeroed();
        p0.next_entry_offset = entry0_len as u32;
        p0.number_of_threads = 1;
        p0.unique_process_id = 1234usize as _;
        p0.inherited_from_unique_process_id = 4usize as _;
        p0.create_time = 999_000;
        p0.session_id = 1;
        p0.handle_count = 42;
        p0.base_priority = 8;
        p0.working_set_private_size = 1024 * 1024;
        p0.working_set_size = 2 * 1024 * 1024;
        p0.private_page_count = 512 * 1024;
        p0.image_name = UNICODE_STRING {
            Length: name_bytes as u16,
            MaximumLength: name_bytes as u16,
            Buffer: base_ptr.add(entry0_name_off).cast::<u16>(),
        };
        ptr::write_unaligned(base_ptr.cast::<NtSystemProcessInformation>(), p0);

        let mut t0: NtSystemExtendedThreadInformation = zeroed();
        t0.thread_info = zeroed::<SYSTEM_THREAD_INFORMATION>();
        t0.thread_info.ClientId.UniqueThread = 77usize as _;
        t0.thread_info.ThreadState = THREAD_STATE_WAITING;
        t0.thread_info.WaitReason = WAIT_REASON_SUSPENDED;
        ptr::write_unaligned(
            base_ptr
                .add(hdr_size)
                .cast::<NtSystemExtendedThreadInformation>(),
            t0,
        );

        let ext0 = NtSystemProcessInformationExtensionPrefix {
            disk_counters: NtProcessDiskCounters {
                bytes_read: 4096,
                bytes_written: 8192,
                ..Default::default()
            },
            context_switches: 12345,
            flags: 3 << 1, // SystemProcessClassificationMemCompression
            user_sid_offset: 0,
        };
        ptr::write_unaligned(
            base_ptr
                .add(entry0_ext_off)
                .cast::<NtSystemProcessInformationExtensionPrefix>(),
            ext0,
        );

        ptr::copy_nonoverlapping(
            name_utf16.as_ptr().cast::<u8>(),
            base_ptr.add(entry0_name_off),
            name_bytes,
        );

        let mut p1: NtSystemProcessInformation = zeroed();
        p1.next_entry_offset = 0;
        p1.number_of_threads = 0;
        p1.unique_process_id = 5678usize as _;
        p1.create_time = 2_000_000;
        p1.session_id = 1;
        p1.handle_count = 10;
        ptr::write_unaligned(
            base_ptr
                .add(entry1_off)
                .cast::<NtSystemProcessInformation>(),
            p1,
        );
        let ext1 = NtSystemProcessInformationExtensionPrefix {
            flags: 0, // Normal
            user_sid_offset: 0,
            ..Default::default()
        };
        ptr::write_unaligned(
            base_ptr
                .add(entry1_ext_off)
                .cast::<NtSystemProcessInformationExtensionPrefix>(),
            ext1,
        );
    }

    let window_map = HashMap::new();
    let mut tid_map = HashMap::new();
    let mut scratch = ProcessSampleScratch::default();
    let totals = parse_raw_process_buffer(
        &buf,
        true,
        &window_map,
        "",
        None,
        None,
        Some(&mut tid_map),
        &mut scratch,
    )
    .expect("valid class-148 synthetic buffer must parse");

    assert_eq!(totals.total_processes, 2);
    assert_eq!(totals.total_threads, 1);
    assert_eq!(totals.total_handles, 52);
    assert_eq!(tid_map.get(&77), Some(&1234));
    assert_eq!(scratch.samples.len(), 2);

    let s0 = scratch.samples[0];
    assert_eq!(s0.key.pid, 1234);
    assert_eq!(scratch.str_slice(s0.name_offset, s0.name_len), "worker.exe");
    assert!(s0.status.contains(ProcessStatusFlags::SUSPENDED));
    assert!(s0.status.contains(ProcessStatusFlags::KERNEL));
    assert_eq!(s0.category, ProcessCategory::System);

    let s1 = scratch.samples[1];
    assert_eq!(s1.key.pid, 5678);
    assert!(!s1.status.contains(ProcessStatusFlags::KERNEL));
    assert_eq!(s1.category, ProcessCategory::Background);

    // Truncating the trailing extension on entry 1 must fail layout validation (`Err(())`)
    // so the fast sampler permanently falls back to class 5.
    scratch.clear();
    let truncated = &buf[..total_len - 8];
    assert!(
        parse_raw_process_buffer(
            truncated,
            true,
            &window_map,
            "",
            None,
            None,
            None,
            &mut scratch
        )
        .is_err(),
        "truncated class-148 extension must trigger layout mismatch error"
    );

    // Corrupting `user_sid_offset` beyond `entry_end` must also fail layout validation.
    let mut bad_sid_buf = buf.clone();
    // SAFETY: `entry1_ext_off + ext_size <= bad_sid_buf.len()`.
    unsafe {
        let bad_ext = NtSystemProcessInformationExtensionPrefix {
            user_sid_offset: 0xFFFF,
            ..Default::default()
        };
        ptr::write_unaligned(
            bad_sid_buf
                .as_mut_ptr()
                .add(entry1_ext_off)
                .cast::<NtSystemProcessInformationExtensionPrefix>(),
            bad_ext,
        );
    }
    scratch.clear();
    assert!(
        parse_raw_process_buffer(
            &bad_sid_buf,
            true,
            &window_map,
            "",
            None,
            None,
            None,
            &mut scratch
        )
        .is_err(),
        "out-of-bounds user_sid_offset must trigger layout mismatch error"
    );
}

#[test]
fn self_background_mode_and_working_set_trim_roundtrip_cleanly() {
    use loom_pal_api::{FastSystemSampler as _, PerfSampleScratch, ProcessSampleScratch};

    super::set_self_background_mode(true);
    super::trim_self_working_set();
    super::set_self_background_mode(false);

    let mut sampler = super::WindowsFastSampler::new();
    let mut proc_scratch = ProcessSampleScratch::default();
    let mut perf_scratch = PerfSampleScratch::default();

    sampler
        .sample_processes(&mut proc_scratch)
        .expect("initial process sample should succeed");
    assert!(!proc_scratch.samples.is_empty());

    sampler.trim_dormant_buffers();
    proc_scratch.shrink_dormant();
    perf_scratch.shrink_dormant();

    // Sampling again after trimming dormant buffers must re-grow cleanly without faulting in
    // Win32 `InternalGetWindowText` or `NtQuerySystemInformation`.
    sampler
        .sample_processes(&mut proc_scratch)
        .expect("post-trim process sample should succeed");
    assert!(!proc_scratch.samples.is_empty());
    sampler
        .sample_performance(&mut perf_scratch)
        .expect("post-trim system perf sample should succeed");
    assert!(perf_scratch.sample.mem_total_bytes > 0);
}
