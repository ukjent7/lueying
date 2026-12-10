//! Exercise the real server (no TSF registration, global hooks or personal profile).
//! Usage: memory.exe SERVER.exe MODEL_DIR glass|ceramic|headless [--measure-only] [--rounds N]

#[cfg(windows)]
mod probe {
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use lueying_protocol::{KeyMsg, Reply, Request};
    use windows::Win32::Foundation::{HANDLE, HWND, RECT};
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2,
    };

    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, GetClientRect, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::{HSTRING, PCWSTR};

    const MIB: usize = 1 << 20;
    struct Own(Child);
    impl Drop for Own {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sample(p: &Own, phase: &str) -> (usize, usize, usize) {
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        m.cb = size_of_val(&m) as u32;
        unsafe {
            GetProcessMemoryInfo(HANDLE(p.0.as_raw_handle()), (&raw mut m).cast(), m.cb).unwrap();
        }
        println!(
            "{phase}\t{}\t{}\t{}\t{}",
            m.WorkingSetSize, m.PeakWorkingSetSize, m.PrivateWorkingSetSize, m.PrivateUsage
        );
        (m.WorkingSetSize, m.PeakWorkingSetSize, m.PrivateUsage)
    }

    fn send(pipe: &mut File, req: Request) -> Reply {
        pipe.write_all(&lueying_protocol::encode(&req).unwrap())
            .unwrap();
        lueying_protocol::decode(&lueying_protocol::read_frame(pipe).unwrap()).unwrap()
    }
    fn pause(ms: u64) {
        sleep(Duration::from_millis(ms));
    }

    fn window(p: &Own, title: &str) -> Option<HWND> {
        let title = HSTRING::from(title);
        let mut after = None;
        while let Ok(hwnd) = unsafe { FindWindowExW(None, after, PCWSTR::null(), &title) } {
            let mut pid = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == p.0.id() {
                return Some(hwnd);
            }
            after = Some(hwnd);
        }
        None
    }

    fn visible(p: &Own, title: &str) -> bool {
        window(p, title).is_some_and(|h| unsafe { IsWindowVisible(h).as_bool() })
    }

    fn wait_visible(p: &Own, title: &str) {
        let start = Instant::now();
        while !visible(p, title) {
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "missing visible {title}"
            );
            pause(20);
        }
    }

    pub(super) fn run() {
        let mut args = std::env::args_os().skip(1);
        let exe = PathBuf::from(args.next().expect("server"))
            .canonicalize()
            .unwrap();
        let models = PathBuf::from(args.next().expect("models"))
            .canonicalize()
            .unwrap();
        for name in ["rerank-unified.safetensors", "rerank-head.safetensors"] {
            assert!(models.join(name).is_file(), "missing model asset {name}");
        }
        let mode = args.next().unwrap().into_string().unwrap();
        assert!(matches!(mode.as_str(), "ceramic" | "glass" | "headless"));
        let (mut measure_only, mut rounds, mut badge) = (false, 8usize, false);
        while let Some(arg) = args.next() {
            if arg == "--measure-only" {
                measure_only = true;
            } else if arg == "--badge" {
                badge = true;
            } else if arg == "--rounds" {
                rounds = args
                    .next()
                    .and_then(|n| n.to_str()?.parse().ok())
                    .expect("--rounds N");
                assert!((1..=1024).contains(&rounds), "rounds must be 1..=1024");
            } else {
                panic!("unknown option: {arg:?}");
            }
        }
        assert!(!badge || mode != "headless", "--badge requires Windows UI");
        let suffix = format!("mem{}", std::process::id());
        let dir = std::env::temp_dir().join(format!(
            "lueying-{suffix}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        fs::create_dir(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let material = if mode == "headless" { "glass" } else { &mode };
        fs::write(&cfg, format!("ui_material = \"{material}\"\n")).unwrap();
        let log = File::create(dir.join("server.log")).unwrap();
        let mut cmd = Command::new(&exe);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("LUEYING_") {
                cmd.env_remove(k);
            }
        }
        cmd.env("APPDATA", &dir)
            .env("LOCALAPPDATA", &dir)
            .env("LUEYING_CONFIG", &cfg)
            .env("LUEYING_PIPE_SUFFIX", &suffix)
            .env("LUEYING_ISOLATED_UI", "1")
            .env("LUEYING_MODEL_DIR", models)
            .env("LUEYING_LOG_DIR", &dir)
            .env("RUNE_GPU_LOG", "1")
            .current_dir(&dir)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        if mode == "headless" {
            cmd.env("LUEYING_SERVER_NO_UI", "1");
        }
        let mut p = Own(cmd.spawn().unwrap());
        println!(
            "profile={}\nphase\tworking_bytes\tpeak_working_bytes\tprivate_working_bytes\tcommit_bytes",
            dir.display()
        );
        let start = Instant::now();
        let mut pipe = loop {
            if let Ok(f) = OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("{}.t{suffix}", lueying_protocol::PIPE_NAME))
            {
                break f;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20) && p.0.try_wait().unwrap().is_none(),
                "server did not start"
            );
            pause(50);
        };
        let status = send(&mut pipe, Request::Status).status.unwrap();
        assert!(
            status.dict_words > 100000 && status.gram && status.rerank_loaded,
            "missing production assets"
        );
        pause(1200);
        if mode != "headless" {
            wait_visible(&p, "lueying-toolbar");
        }
        sample(&p, "toolbar");
        let session = (u64::from(std::process::id()) << 32) | 1;
        send(
            &mut pipe,
            Request::Hello {
                session,
                host: "memory-fixture".into(),
            },
        );
        send(
            &mut pipe,
            Request::SetMode {
                session,
                chinese: true,
            },
        );
        let mut hash = 0xcbf29ce484222325u64;
        let mut keys_us = Vec::new();
        let mut cycle_commit = Vec::new();
        for round in 0..rounds {
            for word in ["nihao", "houxuanchuang", "womenjintianyiqichufaba"] {
                for (at, ch) in word.chars().enumerate() {
                    let start = Instant::now();
                    let r = send(
                        &mut pipe,
                        Request::Key {
                            session,
                            key: KeyMsg::Letter(ch),
                        },
                    );
                    assert!(!r.passthrough && !r.preedit.is_empty());
                    keys_us.push(start.elapsed().as_micros());
                    if at == 0 {
                        send(
                            &mut pipe,
                            Request::Caret {
                                session,
                                left: 150,
                                top: 150,
                                right: 152,
                                bottom: 174,
                            },
                        );
                    }
                    pause(18);
                }
                pause(220);
                let sync = send(&mut pipe, Request::Sync { session });
                assert!(!sync.candidates.is_empty());
                for b in sync.candidates[0].bytes() {
                    hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
                if word == "houxuanchuang" {
                    if mode != "headless" {
                        wait_visible(&p, "lueying-rune-candidate");
                    }
                    send(
                        &mut pipe,
                        Request::Key {
                            session,
                            key: KeyMsg::Tab,
                        },
                    );
                    pause(180);
                    send(
                        &mut pipe,
                        Request::Key {
                            session,
                            key: KeyMsg::Down,
                        },
                    );
                    if round == 0 {
                        sample(&p, "grid");
                        if badge {
                            send(&mut pipe, Request::ToggleFullwidth { session });
                            wait_visible(&p, "lueying-mode-hud");
                            sample(&p, "grid-with-mode-badge");
                            send(&mut pipe, Request::ToggleFullwidth { session });
                        }
                    }
                    send(
                        &mut pipe,
                        Request::Key {
                            session,
                            key: KeyMsg::Tab,
                        },
                    );
                }
                let r = send(
                    &mut pipe,
                    Request::Key {
                        session,
                        key: KeyMsg::Space,
                    },
                );
                assert!(!r.commits.is_empty());
                pause(100);
            }
            cycle_commit.push(sample(&p, &format!("round-{}", round + 1)).2);
        }
        let status = send(&mut pipe, Request::Status).status.unwrap();
        assert!(status.rerank_latency.count > 0, "rerank did not execute");
        // Keep a real connected idle session, as when the host keeps focus between phrases.
        pause(8000);
        let (ws, _, _) = sample(&p, "idle");
        assert!(
            !visible(&p, "lueying-rune-candidate"),
            "candidate did not hide"
        );
        if let Some(hwnd) = window(&p, "lueying-rune-candidate") {
            let mut rect = RECT::default();
            unsafe { GetClientRect(hwnd, &mut rect) }.unwrap();
            println!("parked_client={}x{}", rect.right, rect.bottom);
            assert!(
                rect.right <= 2 && rect.bottom <= 2,
                "old candidate backing is still full-sized"
            );
        }
        // Wake the same session from idle; the first reply and the first visible window
        // are distinct milestones. Keep this last peak in the budget as well.
        let wake = Instant::now();
        let first = send(
            &mut pipe,
            Request::Key {
                session,
                key: KeyMsg::Letter('n'),
            },
        );
        let reply_us = wake.elapsed().as_micros();
        assert!(!first.preedit.is_empty());
        send(
            &mut pipe,
            Request::Caret {
                session,
                left: 150,
                top: 150,
                right: 152,
                bottom: 174,
            },
        );
        if mode != "headless" {
            wait_visible(&p, "lueying-rune-candidate");
        }
        println!(
            "resume_reply_us={reply_us} resume_check_us={}",
            wake.elapsed().as_micros()
        );
        send(
            &mut pipe,
            Request::Key {
                session,
                key: KeyMsg::Esc,
            },
        );
        let (_, peak, _) = sample(&p, "resume");
        send(&mut pipe, Request::Goodbye { session });
        println!(
            "commits={} sample_candidate_hash={hash:x} models=unified",
            rounds * 3
        );
        keys_us.sort_unstable();
        let percentile = |p: usize| keys_us[(keys_us.len() * p).div_ceil(100) - 1];
        println!(
            "key_reply n={} p50_us={} p95_us={} p99_us={}",
            keys_us.len(),
            percentile(50),
            percentile(95),
            percentile(99)
        );
        if !measure_only {
            if rounds >= 24 {
                let mean = |xs: &[usize]| xs.iter().sum::<usize>() / xs.len();
                assert!(
                    mean(&cycle_commit[rounds - 4..]) <= mean(&cycle_commit[4..8]) + 64 * MIB,
                    "private commit kept growing after warm-up"
                );
            }
            assert!(
                ws <= 130 * MIB && peak <= 200 * MIB,
                "working-set budget exceeded"
            );
        }
    }
}

fn main() {
    #[cfg(windows)]
    probe::run();
    #[cfg(not(windows))]
    panic!("Windows only");
}
