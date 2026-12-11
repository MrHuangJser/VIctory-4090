use super::*;

/// The slow limit is lifted once a warm library serves the run, unless
/// forced on (`VICTORY_PIPELINE_SLOW=1`).
#[test]
fn the_slow_limit_is_lifted_with_a_warm_library() {
    assert_eq!(slow_limit_for(None, false, 3), 3, "cold: a quarter of the workers");
    assert_eq!(slow_limit_for(None, true, 3), usize::MAX, "warm: no limit");
    assert_eq!(slow_limit_for(Some(true), true, 3), 3, "VICTORY_PIPELINE_SLOW=1: as before");
    assert_eq!(slow_limit_for(Some(false), false, 3), usize::MAX, "VICTORY_PIPELINE_SLOW=0: none");
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (a, b) = (new(), new());
    let mut queue = Queue::new();
    assert_eq!(queue.push_as(&a, EARLY, true), Some(true));
    assert_eq!(queue.push_as(&b, EARLY, true), Some(true));
    assert!(Arc::ptr_eq(&queue.pop(false, usize::MAX).unwrap(), &a));
    assert!(Arc::ptr_eq(&queue.pop(false, usize::MAX).unwrap(), &b));
}

/// A draw waiting for a pipeline raises the worker making it to normal
/// priority, and the end of the wait lowers it again.
#[test]
fn a_waiting_draw_raises_the_worker_making_its_pipeline() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_LOWEST,
        THREAD_PRIORITY_NORMAL,
    };
    let p = Arc::new(Pending::new(Vec::new(), None));
    let (to_test, from_worker) = std::sync::mpsc::channel::<i32>();
    let (to_worker, from_test) = std::sync::mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        // SAFETY: plain calls on this thread.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
            to_test.send(GetCurrentThreadId() as i32).unwrap();
            for () in from_test {
                to_test.send(GetThreadPriority(GetCurrentThread())).unwrap();
            }
        }
    });
    let id = from_worker.recv().unwrap() as u32;
    let ask = || {
        to_worker.send(()).unwrap();
        from_worker.recv().unwrap()
    };
    boost(&p, true);
    assert_eq!(ask(), THREAD_PRIORITY_LOWEST);
    p.maker.store(u64::from(id), Ordering::SeqCst);
    boost(&p, true);
    assert_eq!(ask(), THREAD_PRIORITY_NORMAL, "raised while a draw waits");
    boost(&p, false);
    assert_eq!(ask(), base_priority(false), "its own again after the wait");
    drop(to_worker);
    worker.join().unwrap();
}

/// The title's description of an early-list pipeline made ready before it
/// gets the same pending pipeline; one not on the list gets its own.
#[test]
fn a_pipeline_made_ready_is_the_one_the_title_gets() {
    let graphics = || None;
    let first = adopt(Pending::new(Vec::new(), graphics()));
    let again = adopt(Pending::new(Vec::new(), graphics()));
    assert!(!Arc::ptr_eq(&first, &again), "not on the early list: each its own");
    super::super::library::note_used(&first.key);
    let ready = adopt(Pending::new(Vec::new(), graphics()));
    let title = adopt(Pending::new(Vec::new(), graphics()));
    assert!(Arc::ptr_eq(&ready, &title), "on the early list: one for its key");
}

#[test]
fn save_timer_is_off_unless_asked() {
    assert_eq!(save_timer_from(None), None);
    assert_eq!(save_timer_from(Some("0")), None);
    assert_eq!(save_timer_from(Some("x")), None);
    assert_eq!(save_timer_from(Some("20")), Some(Duration::from_secs(20)));
    assert_eq!(save_timer_from(Some("1")), Some(Duration::from_secs(5)));
}

#[test]
fn compute_budget_ignores_older_frames() {
    let mut spent = (u64::MAX, Duration::ZERO);
    assert_eq!(compute_time_for_frame(&mut spent, 41).copied(), Some(Duration::ZERO));
    let exhausted = Duration::from_secs(3);
    *compute_time_for_frame(&mut spent, 42).unwrap() = exhausted;
    assert!(compute_time_for_frame(&mut spent, 41).is_none());
    assert_eq!(compute_time_for_frame(&mut spent, 42).copied(), Some(exhausted));
    assert_eq!(compute_time_for_frame(&mut spent, 43).copied(), Some(Duration::ZERO));
}

#[test]
fn worker_count_follows_the_processors_and_the_switch() {
    assert_eq!(worker_count(None, 1), 2);
    assert_eq!(worker_count(None, 24), 16);
    assert_eq!(worker_count(None, 64), 16);
    assert_eq!(worker_count(Some(0), 24), 1);
    assert_eq!(worker_count(Some(20), 24), 20);
    assert_eq!(worker_count_for(None, 8, true), 6);
    assert_eq!(worker_count_for(None, 16, true), 8);
    assert_eq!(worker_count_for(None, 24, true), 8);
    assert_eq!(worker_count_for(Some(12), 8, true), 12);
}

/// A compile the memory guard put off is not recorded as refused: the
/// pipeline is made again once the pause is over and the memory is back.
#[test]
fn a_compile_put_off_for_memory_is_tried_again_not_recorded() {
    let slot: OnceLock<Option<u32>> = OnceLock::new();
    // Put off for memory: nothing recorded, so a later build still can be.
    assert!(!settle(&slot, None, true));
    assert!(slot.get().is_none());
    // The memory is back: made, and recorded once.
    assert!(settle(&slot, Some(7), false));
    assert_eq!(slot.get(), Some(&Some(7)));
    assert!(!settle(&slot, Some(8), false), "recorded once");
    // A build that gave something is recorded even if a compile of
    // another pipeline was put off on the thread meanwhile.
    let other: OnceLock<Option<u32>> = OnceLock::new();
    assert!(settle(&other, Some(1), true));
    // The host's own refusal is recorded for the run, as before.
    let own: OnceLock<Option<u32>> = OnceLock::new();
    assert!(settle(&own, None, false));
    assert_eq!(own.get(), Some(&None));
}

/// The same through [`Pending::make_with`]: the first build is put off for
/// memory and leaves the pipeline unmade and unqueued, paused; after the
/// pause the next build is made and recorded.
#[test]
fn a_pipeline_whose_compile_was_put_off_for_memory_is_made_later() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    p.queue_state.store(MAKING, Ordering::Relaxed);
    p.make_with(|| {
        // What the gate does on this thread when it will not start a compile.
        let low = Some(crate::memguard::Figures { physical: 1 << 35, free_physical: 1 << 36, free_commit: 1 << 30 });
        crate::memguard::refuse_compile("a test", crate::memguard::Verdict::Commit, low);
        None
    });
    assert!(p.made.get().is_none(), "not recorded as refused");
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED, "the next ask queues it again");
    assert!(p.retry_waits(), "but not at once");
    assert!(!crate::memguard::deferred(), "the thread's flag is taken");
    // Not queued during the pause, and a draw does not wait for it.
    start(&p, REQUESTED);
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    let began = Instant::now();
    assert!(ready(&p).is_none());
    assert!(began.elapsed() < Duration::from_millis(400), "no budget spent waiting for a paused pipeline");
    // The pause is over and the memory is back: the build runs again.
    p.retry_at.store(0, Ordering::Relaxed);
    assert!(!p.retry_waits());
    let mut ran = false;
    p.make_with(|| {
        ran = true;
        None
    });
    assert!(ran);
    assert!(matches!(p.made.get(), Some(None)), "now recorded (here: the host had no pipeline for no shaders)");
}

/// A panic after a compile was put off on the thread is a failure of its
/// own, recorded, not a pause.
#[test]
fn a_panicking_build_is_recorded_even_after_a_put_off_compile() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    p.make_with(|| {
        crate::memguard::refuse_compile("a test", crate::memguard::Verdict::Commit, None);
        panic!("synthetic build panic after a compile was put off")
    });
    assert!(matches!(p.made.get(), Some(None)));
    assert!(!p.retry_waits());
}

/// A first use queues the pipeline and, within the budget, gets the
/// worker's answer (here: no host pipeline for no shaders).
#[test]
fn first_use_is_made_by_a_worker() {
    let p = Arc::new(Pending::new(Vec::new(), None));
    assert!(ready(&p).is_none());
    assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    let started = Instant::now();
    while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
        std::thread::yield_now();
    }
    assert!(matches!(p.made.get(), Some(None)));
}

/// A panic inside a build must not take the worker thread with it, nor
/// leave the queue entry open for ever.
#[test]
fn a_panicking_pipeline_is_refused_and_the_worker_continues() {
    let bad = Arc::new(Pending::new(Vec::new(), None));
    let good = Arc::new(Pending::new(Vec::new(), None));
    let failed = bad.clone();
    let next = good.clone();
    let worker = std::thread::spawn(move || {
        failed.make_with(|| panic!("synthetic pipeline build panic"));
        next.make_with(|| None);
    });

    worker.join().expect("the pipeline worker should survive");
    assert!(matches!(bad.made.get(), Some(None)));
    assert!(matches!(good.made.get(), Some(None)));

    bad.make_with(|| panic!("the refused pipeline should stay complete"));
    assert!(matches!(bad.made.get(), Some(None)));
}

/// A pipeline left out on purpose (a ray-tracing resolve without the structure builder)
/// is never queued, so never made: it is counted as left out, and named so, not as
/// "being made" (some 630 indirect dispatches a frame were, in every gameplay frame).
#[test]
fn pipelines_left_out_are_counted_and_never_queued() {
    let mut p = Pending::new(Vec::new(), None);
    p.left_out = Some("shades ray-tracing hits without BVH, left out");
    let p = Arc::new(p);
    let before = LEFT_OUT.load(Ordering::Relaxed);
    assert!(ready(&p).is_none());
    assert!(ready(&p).is_none());
    assert!(!now(&p));
    assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
    assert!(p.made.get().is_none());
    assert!(LEFT_OUT.load(Ordering::Relaxed) >= before + 2);
    #[cfg(feature = "diagnostics")]
    assert_eq!(
        missing(&p).as_deref(),
        Some("left out on purpose: shades ray-tracing hits without BVH, left out")
    );
}

/// The heads' blend-shape map is a first-scene producer: started when the
/// title creates its pipeline, first in the workers' queue, and its dispatch
/// waits with the passes over the screen's budget, not the ordinary one.
#[test]
fn the_head_blend_shape_map_is_made_at_creation() {
    let shader = |hash: &str| {
        Arc::new(Shader {
            stage: "compute",
            hash: hash.to_owned(),
            container: Vec::new(),
            #[cfg(windows)]
            ambient: None,
            #[cfg(windows)]
            mirror: None,
            #[cfg(windows)]
            translated: OnceLock::new(),
            #[cfg(windows)]
            masked: false,
            #[cfg(windows)]
            masked_twin: OnceLock::new(),
        })
    };
    let head = Pending::new(vec![shader(HEAD_BLEND_SHAPE_MAP)], None);
    assert!(head.scene_input && head.screen, "made at creation, with the screen passes' budget");
    let other = Pending::new(vec![shader("0123456789abcdef")], None);
    assert!(!other.scene_input && !other.screen);
}

#[test]
fn pending_pipeline_is_recorded_for_the_next_launch() {
    let mut p = Pending::new(Vec::new(), None);
    p.key = "pending-pipeline-test".to_owned();
    // Simulate a worker that has taken the job but cannot finish it yet.
    p.queue_state.store(MAKING, Ordering::Relaxed);
    let p = Arc::new(p);

    assert!(!super::super::library::wanted_early(&p.key));
    let _r = ready(&p);
    // A compute pipeline is made on the asking thread (#243): nothing waits
    // for the next launch.
    assert!(p.made.get().is_some());
}

/// Kept workers go to compute ones a dispatch asked for, or to graphics.
#[test]
fn kept_workers_are_not_for_early_compute_ones() {
    let compute = || Arc::new(Pending::new(Vec::new(), None));
    let (early_a, early_b, long_c, asked) = (compute(), compute(), compute(), compute());
    let mut queue = Queue::new();
    queue.early_compute_cap = 1;
    queue.push_as(&early_a, EARLY, false);
    queue.push_as(&early_b, EARLY, false);
    queue.push_as(&long_c, EARLY, true);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early_a));
    assert!(queue.pop(false, 1).is_none(), "the kept worker is not for early or slow ones");
    queue.push_as(&asked, REQUESTED, false);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
    assert_eq!(queue.early_compute_now, 1, "an asked-for one is not counted");
    queue.early_compute_now -= 1;
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early_b));
}

#[test]
fn draws_promote_early_pipelines_without_claiming_them_twice() {
    let earlier = Arc::new(Pending::new(Vec::new(), None));
    let promoted = Arc::new(Pending::new(Vec::new(), None));
    let requested = Arc::new(Pending::new(Vec::new(), None));
    let mut queue = Queue::new();

    assert_eq!(queue.push(&earlier, EARLY), Some(true));
    assert_eq!(queue.push(&promoted, EARLY), Some(true));
    assert_eq!(queue.push(&requested, REQUESTED), Some(true));
    assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
    assert_eq!(queue.push(&promoted, REQUESTED), None);

    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
    assert_eq!(queue.push(&promoted, REQUESTED), None);
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
    assert!(queue.pop(false, 1).is_none());
}

/// A worker of what draws wait on takes screen and asked ones, and
/// leaves the early and slow lists to the others.
#[test]
fn asked_workers_leave_the_slow_list() {
    let of = |screen| {
        let mut p = Pending::new(Vec::new(), None);
        p.screen = screen;
        Arc::new(p)
    };
    let (slow, early, asked, screen) = (of(false), of(false), of(false), of(true));
    let mut queue = Queue::new();
    assert_eq!(queue.push_as(&slow, EARLY, true), Some(true));
    assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
    assert_eq!(queue.push_as(&asked, REQUESTED, false), Some(true));
    assert_eq!(queue.push_as(&screen, REQUESTED, false), Some(true));
    assert!(Arc::ptr_eq(&queue.pop_in(false, true, 1).unwrap(), &screen));
    assert!(Arc::ptr_eq(&queue.pop_in(false, true, 1).unwrap(), &asked));
    assert!(queue.pop_in(false, true, 1).is_none());
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &slow));
}

#[test]
fn promoted_work_releases_its_early_references_while_requests_continue() {
    let mut queue = Queue::new();
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (regular, slow) = (new(), new());
    queue.push_as(&regular, EARLY, false);
    queue.push_as(&slow, EARLY, true);
    let mut completed = Vec::new();
    for i in 0..128 {
        let p = new();
        completed.push(Arc::downgrade(&p));
        assert_eq!(queue.push_as(&p, EARLY, i % 2 == 0), Some(true));
        assert_eq!(queue.push_as(&p, REQUESTED, false), Some(false));
        assert!(Arc::ptr_eq(&p, &queue.pop(false, 1).unwrap()));
    }
    let held = completed.iter().filter(|p| p.strong_count() != 0).count();
    assert!(held <= 2, "{held} completed jobs still held by early queues");
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &regular));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &slow));
    assert!(queue.pop(false, 1).is_none());
}

#[test]
fn pipelines_known_to_take_long_leave_workers_for_the_others() {
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (long, longer, asked, quick) = (new(), new(), new(), new());
    let mut queue = Queue::new();
    for p in [&long, &longer, &asked] {
        assert_eq!(queue.push_as(p, EARLY, true), Some(true));
    }
    assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
    // The quick one first, then one long one at a time; one a draw asks
    // for waits for nobody.
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
    assert!(queue.pop(false, 1).is_none());
    assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
    assert!(!asked.was_slow.load(Ordering::Relaxed));
    assert!(queue.pop(false, 1).is_none());
    queue.slow_now -= 1;
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
    assert!(queue.pop(false, 1).is_none());
}

#[test]
fn slow_pipelines_get_the_quiet_limit_while_nothing_else_is_queued() {
    let mut queue = Queue::new();
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
    let long = Arc::new(Pending::new(Vec::new(), None));
    assert_eq!(queue.push_as(&long, EARLY, true), Some(true));
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
    let quick = Arc::new(Pending::new(Vec::new(), None));
    assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
    assert_eq!(queue.slow_cap(), slow_limit());
    queue.others_at = Instant::now().checked_sub(QUIET);
    assert_eq!(queue.slow_cap(), quiet_slow_limit());
}

#[test]
fn the_quiet_slow_limit_follows_its_switch() {
    assert_eq!(quiet_limit(None, 24, 6), 6);
    assert_eq!(quiet_limit(Some("0"), 24, 6), 6);
    assert_eq!(quiet_limit(Some("3/4"), 24, 6), 18);
    assert_eq!(quiet_limit(Some("3/4"), 4, 2), 3);
    assert_eq!(quiet_limit(Some("all"), 24, 6), 24);
    assert_eq!(quiet_limit(Some("all"), 1, 1), 1);
}

/// Passes over the screen go before all others, and workers of their own
/// take nothing else.
#[test]
fn passes_over_the_screen_go_first() {
    let of = |screen| {
        let mut p = Pending::new(Vec::new(), None);
        p.screen = screen;
        Arc::new(p)
    };
    let (world, screen) = (of(false), of(true));
    let mut queue = Queue::new();
    assert_eq!(queue.push(&world, REQUESTED), Some(true));
    assert_eq!(queue.push(&screen, REQUESTED), Some(true));
    assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
    assert!(queue.pop(true, 1).is_none());
    assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
}

#[test]
fn dead_rt_container_matcher_skips_only_rt_passes_and_never_non_rt_skinning() {
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningRigidVelocity_1c34db0a_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningTreeAnimVelocity_a1b2c3d4_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSComputeSkinningPedSecMotionVelocity_deadbeef_Wrapped\0.."),
        Some(DeadRtKind::Skin)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CSGenerateHairVB_c88a8f19_Wrapped\0.."),
        Some(DeadRtKind::Hair)
    );

    // Non-RT raster/cloth skinning passes must NEVER match.
    assert_eq!(
        dead_rt_kind(b"..\0CS_PedStandardSkinning_3_00aa11bb_Wrapped\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_PosOnlyLodSkinning_01234567_Wrapped\0.."),
        None
    );
    assert_eq!(dead_rt_kind(b"..\0computeclothSkinning\0.."), None);
    assert_eq!(dead_rt_kind(b"..\0PS_PedSkin_0001\0.."), None);

    // BVH trace passes match, while Voxels / Fallback / TemporalResolve NEVER match.
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed\0.."),
        Some(DeadRtKind::ProbeTraceBvh)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_Voxels\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_Fallback\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_ShaderBinning_WithFar\0.."),
        Some(DeadRtKind::RaytraceVBuffer)
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_Voxels_RayBinning\0.."),
        None
    );
    assert_eq!(
        dead_rt_kind(b"..\0CS_RaytraceVBuffer_Fallback\0.."),
        None
    );

    // Primary gather-copy is classified separately (opt-in only).
    assert_eq!(
        dead_rt_kind(b"..\0CS_Primary_GatherCopy_00112233_Wrapped\0.."),
        Some(DeadRtKind::PrimaryGatherCopy)
    );
}

#[test]
fn dead_rt_policy_is_opt_in_independent_and_blocked_when_builder_is_on() {
    use std::ffi::OsStr;
    let s = OsStr::new;

    assert_eq!(
        DeadRtPolicy::from_env(None, None, None),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("0")), Some(s("0")), Some(s("0"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(None, Some(s("1")), None),
        DeadRtPolicy {
            skip_dead: true,
            skip_gather_copy: false,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(None, None, Some(s("1"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: true,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("0")), Some(s("1")), Some(s("1"))),
        DeadRtPolicy {
            skip_dead: true,
            skip_gather_copy: true,
        }
    );
    assert_eq!(
        DeadRtPolicy::from_env(Some(s("1")), Some(s("1")), Some(s("1"))),
        DeadRtPolicy {
            skip_dead: false,
            skip_gather_copy: false,
        }
    );
}

#[test]
fn dead_rt_policy_gates_pending_pipelines_by_stage_and_opt_in() {
    let shader = |stage: &'static str, name: &[u8]| {
        Arc::new(Shader {
            stage,
            hash: "1122334455667788".to_owned(),
            container: name.to_vec(),
            ambient: None,
            mirror: None,
            translated: OnceLock::from(None),
            masked: false,
            masked_twin: OnceLock::new(),
        })
    };
    let skip_dead_only = DeadRtPolicy {
        skip_dead: true,
        skip_gather_copy: false,
    };
    let gather_only = DeadRtPolicy {
        skip_dead: false,
        skip_gather_copy: true,
    };
    let default_off = DeadRtPolicy {
        skip_dead: false,
        skip_gather_copy: false,
    };

    let rt_skin = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        skip_dead_only,
    );
    assert!(rt_skin.left_out.is_some());

    let non_compute = Pending::new_with(
        vec![shader("vertex", b"CSComputeSkinningRigidVelocity_1")],
        None,
        skip_dead_only,
    );
    assert_eq!(non_compute.left_out, None);

    let ped_skin = Pending::new_with(
        vec![shader("compute", b"CS_PedStandardSkinning_3")],
        None,
        skip_dead_only,
    );
    assert_eq!(ped_skin.left_out, None);

    let gather_without_opt_in = Pending::new_with(
        vec![shader("compute", b"CS_Primary_GatherCopy_1")],
        None,
        skip_dead_only,
    );
    assert_eq!(gather_without_opt_in.left_out, None);

    let gather_independent = Pending::new_with(
        vec![shader("compute", b"CS_Primary_GatherCopy_1")],
        None,
        gather_only,
    );
    assert!(gather_independent.left_out.is_some());

    let rt_skin_under_gather_only = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        gather_only,
    );
    assert_eq!(rt_skin_under_gather_only.left_out, None);

    let rt_skin_default = Pending::new_with(
        vec![shader("compute", b"CSComputeSkinningRigidVelocity_1")],
        None,
        default_off,
    );
    assert_eq!(rt_skin_default.left_out, None);
}

#[test]
fn deferred_screen_pass_wakes_waiter_immediately() {
    let mut p = Pending::new(Vec::new(), None);
    p.screen = true;
    let p = Arc::new(p);
    let waiter = Arc::clone(&p);
    let started = Instant::now();
    let deferrer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        waiter.defer();
    });
    wait(&p, 999_001);
    let elapsed = started.elapsed();
    deferrer.join().unwrap();
    assert!(p.retry_waits());
    assert!(
        elapsed < Duration::from_millis(500),
        "wait() stalled for {elapsed:?} instead of waking on Pending::defer()"
    );
    // A subsequent call while deferred must return immediately without waiting.
    let instant_start = Instant::now();
    wait(&p, 999_002);
    assert!(instant_start.elapsed() < Duration::from_millis(50));
}

#[test]
fn bg_compute_strictly_yields_caps_concurrency_and_promotes() {
    let new = || Arc::new(Pending::new(Vec::new(), None));
    let (bg1, bg2, bg3, early, req) = (new(), new(), new(), new(), new());
    let mut queue = Queue::new();

    assert_eq!(queue.push_as(&bg1, BG_COMPUTE, false), Some(true));
    assert_eq!(queue.push_as(&bg2, BG_COMPUTE, false), Some(true));
    assert_eq!(queue.push_as(&bg3, BG_COMPUTE, false), Some(true));
    assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
    assert_eq!(queue.push_as(&req, REQUESTED, false), Some(true));

    // Requested and early always drain before any BG_COMPUTE work.
    assert!(Arc::ptr_eq(&queue.pop_with_bg(false, false, usize::MAX, true).unwrap(), &req));
    assert!(Arc::ptr_eq(&queue.pop_with_bg(false, false, usize::MAX, true).unwrap(), &early));

    // Cold library or host memory pressure (`allow_bg = false`) blocks BG_COMPUTE.
    assert!(queue.pop_with_bg(false, false, usize::MAX, false).is_none());
    // Asked-only and screen-only workers never pop BG_COMPUTE.
    assert!(queue.pop_with_bg(true, false, usize::MAX, true).is_none());
    assert!(queue.pop_with_bg(false, true, usize::MAX, true).is_none());

    // Promoting bg3 to REQUESTED bypasses the BG_COMPUTE queue and cap.
    assert_eq!(queue.push_as(&bg3, REQUESTED, false), Some(false));
    assert!(Arc::ptr_eq(&queue.pop_with_bg(false, false, usize::MAX, true).unwrap(), &bg3));

    // Warm, unpressured workers pop up to BG_COMPUTE_CAP (2) concurrently.
    let got1 = queue.pop_with_bg(false, false, usize::MAX, true).unwrap();
    assert!(Arc::ptr_eq(&got1, &bg1));
    assert!(got1.was_bg_compute.load(Ordering::Relaxed));
    let got2 = queue.pop_with_bg(false, false, usize::MAX, true).unwrap();
    assert!(Arc::ptr_eq(&got2, &bg2));
    assert_eq!(queue.bg_compute_now, BG_COMPUTE_CAP);

    // Extra BG_COMPUTE item waits while BG_COMPUTE_CAP workers are busy.
    let bg4 = new();
    assert_eq!(queue.push_as(&bg4, BG_COMPUTE, false), Some(true));
    assert!(queue.pop_with_bg(false, false, usize::MAX, true).is_none());
    queue.bg_compute_now -= 1;
    let got4 = queue.pop_with_bg(false, false, usize::MAX, true).unwrap();
    assert!(Arc::ptr_eq(&got4, &bg4));
}

#[test]
fn depth_only_pipelines_jump_ahead_of_general_requested_draws() {
    let mut general_g = GraphicsState::default();
    general_g.targets.NumRenderTargets = 1;
    general_g.targets.RTFormats[0] = DXGI_FORMAT(28);
    general_g.depth_format = DXGI_FORMAT(40);
    assert!(!general_g.depth_only());

    let mut depth_g = GraphicsState::default();
    depth_g.targets.NumRenderTargets = 0;
    depth_g.depth_format = DXGI_FORMAT(40);
    assert!(depth_g.depth_only());

    let general = Arc::new(Pending::new(Vec::new(), Some(Box::new(general_g))));
    let depth_only = Arc::new(Pending::new(Vec::new(), Some(Box::new(depth_g))));
    let mut queue = Queue::new();

    assert_eq!(queue.push_as(&general, REQUESTED, false), Some(true));
    assert_eq!(queue.push_as(&depth_only, REQUESTED, false), Some(true));

    let first = queue.pop_with_bg(false, false, usize::MAX, true).unwrap();
    let second = queue.pop_with_bg(false, false, usize::MAX, true).unwrap();
    assert!(Arc::ptr_eq(&first, &depth_only), "depth-only shadow/z-prepass must pop before general draws");
    assert!(Arc::ptr_eq(&second, &general));
}

#[test]
fn pso_idle_thresholds_scale_down_under_ram_pressure() {
    let (g_drawn, g_unasked) = pso_idle_thresholds_ms(crate::host::MemoryZone::Green, 120);
    let (y_drawn, y_unasked) = pso_idle_thresholds_ms(crate::host::MemoryZone::Yellow, 120);
    let (r_drawn, r_unasked) = pso_idle_thresholds_ms(crate::host::MemoryZone::Red, 120);
    assert_eq!((g_drawn, g_unasked), (120_000, 30_000));
    assert_eq!((y_drawn, y_unasked), (45_000, 15_000));
    assert_eq!((r_drawn, r_unasked), (15_000, 5_000));
    assert!(g_unasked < g_drawn);
    assert!(y_drawn < g_drawn && r_drawn < y_drawn);
}

#[test]
fn pso_eviction_splits_drawn_and_unasked_on_high_vram() {
    use crate::host::MemoryZone::{Green, Red, Yellow};
    use crate::host::VramZone;
    const GIB: u64 = 1 << 30;
    // 16-24 GiB GPU (DXGI budget >= 14 GiB) unless VRAM hits true Red (>=94%)
    // or host commit is exhausted: keep 100% of drawn PSOs pinned (even during
    // soft VramZone::Yellow 86% dips!) while allowing never-drawn startup PSOs
    // to evict cleanly in Green, Yellow, and soft-RAM Red zones.
    for budget in [15 * GIB, 22 * GIB] {
        for vram in [VramZone::Green, VramZone::Yellow] {
            assert_eq!(should_evict_psos(Green, false, false, Some(budget), vram), (false, true));
            assert_eq!(should_evict_psos(Yellow, false, false, Some(budget), vram), (false, true));
            assert_eq!(should_evict_psos(Red, false, false, Some(budget), vram), (false, true));
        }
        // Real commit exhaustion OR true VramZone::Red evicts both for OOM safety.
        assert_eq!(should_evict_psos(Green, false, true, Some(budget), VramZone::Green), (true, true));
        assert_eq!(should_evict_psos(Green, false, false, Some(budget), VramZone::Red), (true, true));
        // Explicit VICTORY_PSO_IDLE_S override is honored for both classes.
        assert_eq!(should_evict_psos(Green, true, false, Some(budget), VramZone::Green), (true, true));
    }
    // Smaller (< 14 GiB) or unknown GPU keeps Green drawn-skip / Yellow+Red full-evict behavior,
    // while still allowing unasked startup PSOs to evict.
    assert_eq!(should_evict_psos(Green, false, false, Some(10 * GIB), VramZone::Green), (false, true));
    assert_eq!(should_evict_psos(Yellow, false, false, Some(10 * GIB), VramZone::Green), (true, true));
    assert_eq!(should_evict_psos(Red, false, false, Some(10 * GIB), VramZone::Green), (true, true));
    assert_eq!(should_evict_psos(Green, false, false, None, VramZone::Green), (false, true));
    assert_eq!(should_evict_psos(Yellow, false, false, None, VramZone::Green), (true, true));
}
