//! The WeCom daemon starts a short-lived worker every status round (switch scan,
//! network probe) and drops the worker's result on the main thread. The C
//! library allocator must reuse that memory: on the router a per-thread
//! allocator that never returns freed slots to other threads grew the daemon by
//! about 0.45 MiB an hour. Run on the router with the release-linked test binary.

#[cfg(target_os = "linux")]
#[test]
fn worker_results_dropped_on_the_main_thread_do_not_grow_resident_memory() {
    use std::thread;

    const WARM_UP: usize = 300;
    const ROUNDS: usize = 3_000;
    const ALLOWED_GROWTH_KIB: u64 = 128;

    fn resident_anon_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|value| value.trim().trim_end_matches(" kB").parse().ok())
            .expect("RssAnon in /proc/self/status")
    }

    // Like switches::Watch: the worker builds group labels, the main thread
    // keeps them until the next round replaces them.
    let round = |index: usize, previous: &mut Vec<String>| {
        let worker = thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let scratch: Vec<String> = (0..64).map(|i| format!("{index}:{i:>40}")).collect();
                (0..24)
                    .map(|i| format!("group-{index}-{i}-{}", scratch[i].len()))
                    .collect::<Vec<_>>()
            })
            .unwrap();
        // The main loop keeps allocating while the worker runs.
        let mut polls = Vec::new();
        while !worker.is_finished() {
            polls.push(format!("poll-{index}-{}", polls.len()));
            if polls.len() > 32 {
                polls.clear();
            }
            thread::yield_now();
        }
        *previous = worker.join().unwrap();
    };

    let mut kept = Vec::new();
    for index in 0..WARM_UP {
        round(index, &mut kept);
    }
    let before = resident_anon_kib();
    for index in WARM_UP..ROUNDS {
        round(index, &mut kept);
    }
    let growth = resident_anon_kib().saturating_sub(before);
    assert!(
        growth <= ALLOWED_GROWTH_KIB,
        "resident anonymous memory grew {growth} KiB over {} worker rounds",
        ROUNDS - WARM_UP
    );
}
