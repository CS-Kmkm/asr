//! Opt-in coverage of the real asynchronous Chromium UI Automation provider.
use super::*;
use std::{thread, time::Duration};
use windows::Win32::{
    System::{DataExchange::GetClipboardSequenceNumber, Threading::AttachThreadInput},
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow},
};

struct ClipboardCleanup<'a> {
    original: Option<clipboard::Snapshot>,
    draft: &'a str,
    corrected: &'a str,
}
impl Drop for ClipboardCleanup<'_> {
    fn drop(&mut self) {
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if clipboard_win::get_clipboard_string()
            .is_ok_and(|text| text == self.draft || text == self.corrected)
        {
            if let Some(original) = self.original.take() {
                let _ = clipboard::restore(original, sequence);
            }
        }
    }
}

struct Apartment(bool);
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[test]
#[ignore = "interactive diagnostic: uses an isolated Chrome profile and synthetic local page"]
fn chromium_confirms_provisional_selection_before_replacement() {
    for (draft, corrected) in [
        ("draft", "corrected"),
        ("仮の\r\n文章📝", "補正済みの\r\n文章📝"),
    ] {
        chromium_round_trip(draft, corrected);
    }
}

fn chromium_round_trip(draft: &str, corrected: &str) {
    use windows::Win32::{System::Com::*, UI::Accessibility::*};
    let fixture = tempfile::tempdir().unwrap();
    let page = fixture.path().join("probe.html");
    std::fs::write(&page, "<title>ASR Correction Probe</title><textarea aria-label='ASR Correction Probe' autofocus>prefix  suffix</textarea><script>document.querySelector('textarea').setSelectionRange(7,7)</script>").unwrap();
    let mut child =
        std::process::Command::new("C:/Program Files/Google/Chrome/Application/chrome.exe")
            .arg(format!(
                "--user-data-dir={}",
                fixture.path().join("profile").display()
            ))
            .arg(format!(
                "--app=file:///{}",
                page.display().to_string().replace('\\', "/")
            ))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let _clipboard = ClipboardCleanup {
            original: Some(clipboard::snapshot().unwrap()),
            draft,
            corrected,
        };
        let _apartment = Apartment(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        let process_condition = automation
            .CreatePropertyCondition(
                UIA_ProcessIdPropertyId,
                &windows::core::VARIANT::from(child.id() as i32),
            )
            .unwrap();
        let root = automation.GetRootElement().unwrap();
        let mut browser = None;
        for _ in 0..50 {
            if let Ok(el) = root.FindFirst(TreeScope_Children, &process_condition) {
                browser = Some(el);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let browser = browser.expect("isolated browser window");
        let hwnd = browser.CurrentNativeWindowHandle().unwrap();
        let current_thread = windows::Win32::System::Threading::GetCurrentThreadId();
        let foreground_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let attached = AttachThreadInput(current_thread, foreground_thread, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
        let name = automation
            .CreatePropertyCondition(
                UIA_NamePropertyId,
                &windows::core::VARIANT::from("ASR Correction Probe"),
            )
            .unwrap();
        let edit_type = automation
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::core::VARIANT::from(UIA_EditControlTypeId.0),
            )
            .unwrap();
        let condition = automation.CreateAndCondition(&name, &edit_type).unwrap();
        let mut edit = None;
        for _ in 0..50 {
            if let Ok(el) = browser.FindFirst(TreeScope_Descendants, &condition) {
                edit = Some(el);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let edit = edit.expect("isolated textarea");
        edit.SetFocus().unwrap();
        thread::sleep(Duration::from_millis(200));
        let backend = PlatformBackend::new();
        let target = backend.capture_target().unwrap();
        assert_eq!(target.process_id, child.id());
        assert_eq!(
            backend.ime_composition_active(&target).unwrap(),
            Some(false)
        );
        let monitor = InputMonitor::default();
        monitor.test_set_available(true);
        let mut session = batch::begin(
            &backend,
            InjectionOptions::default(),
            draft,
            &target,
            &monitor,
        )
        .unwrap()
        .unwrap();
        assert_eq!(session.result, InsertResult::ClipboardPaste);
        assert!(session.replacement.is_some());
        for text in [corrected, draft] {
            assert_eq!(
                batch::update(
                    &backend,
                    InjectionOptions::default(),
                    &mut session,
                    text,
                    &monitor,
                    false
                )
                .unwrap(),
                InsertResult::ClipboardPaste
            );
            let value: IUIAutomationValuePattern =
                edit.GetCurrentPatternAs(UIA_ValuePatternId).unwrap();
            assert_eq!(
                value.CurrentValue().unwrap().to_string(),
                format!("prefix {} suffix", normalize_text(text))
            );
        }
        let result = batch::finish(
            &backend,
            InjectionOptions::default(),
            &mut session,
            corrected,
            &monitor,
        )
        .unwrap();
        assert_eq!(result, InsertResult::ClipboardPaste);
        let value: IUIAutomationValuePattern =
            edit.GetCurrentPatternAs(UIA_ValuePatternId).unwrap();
        assert_eq!(
            value.CurrentValue().unwrap().to_string(),
            format!("prefix {} suffix", normalize_text(corrected))
        );
    }));
    let _ = child.kill();
    let _ = child.wait();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

fn nearest_rank_percentile(values: &[f64], fraction: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let rank = ((fraction * sorted.len() as f64).ceil() as usize).max(1);
    sorted[rank - 1]
}

fn print_paste_span_summary(label: &str, samples_ms: &[f64]) {
    let min = samples_ms.iter().copied().fold(f64::INFINITY, f64::min);
    let max = samples_ms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let p50 = nearest_rank_percentile(samples_ms, 0.50);
    let p95 = nearest_rank_percentile(samples_ms, 0.95);
    println!(
        "[{label}] n={} min={min:.2}ms p50={p50:.2}ms p95={p95:.2}ms max={max:.2}ms samples={samples_ms:.2?}",
        samples_ms.len()
    );
}

#[test]
#[ignore = "interactive Windows GUI paste span benchmark: spawns an external Win32 EDIT target and measures EM_REPLACESEL (default) or clipboard paste (ASR_NATIVE_EDIT_INSERT=0); requires foreground focus"]
fn measure_win32_edit_paste_span_interactive() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = manifest_dir
        .parent()
        .expect("repo root")
        .join("scripts")
        .join("win32_edit_target.py");
    assert!(script.is_file(), "missing helper: {}", script.display());

    let mut child = Command::new("uv")
        .args(["run", "--no-project", "python"])
        .arg(&script)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn scripts/win32_edit_target.py via uv");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        let mut ready = String::new();
        stdout.read_line(&mut ready).expect("read READY line");
        let parts: Vec<_> = ready.split_whitespace().collect();
        assert_eq!(
            parts.first().copied(),
            Some("READY"),
            "unexpected output: {ready}"
        );
        let pid: u32 = parts[1].parse().expect("target pid");
        let hwnd_raw: isize = parts[2].parse().expect("target hwnd");

        unsafe {
            let hwnd = windows::Win32::Foundation::HWND(hwnd_raw as *mut _);
            let current_thread = windows::Win32::System::Threading::GetCurrentThreadId();
            let foreground_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let attached = AttachThreadInput(current_thread, foreground_thread, true).as_bool();
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(current_thread, foreground_thread, false);
            }
        }

        let backend = PlatformBackend::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut target = None;
        println!(
            "Waiting for foreground focus on 'ASR Win32 Edit Paste Benchmark' (pid={pid}); click the window if Windows blocked SetForegroundWindow..."
        );
        while Instant::now() < deadline {
            if let Ok(captured) = backend.capture_target() {
                if captured.process_id == pid && captured.control_handle != captured.window_handle {
                    target = Some(captured);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        let target = target.expect(
            "Win32 EDIT target did not receive foreground focus within 10s (interactive foreground session required)",
        );

        let expect_direct = native_edit_insert_enabled(
            crate::environment::value("ASR_NATIVE_EDIT_INSERT").as_deref(),
        );
        let expected_result = if expect_direct {
            InsertResult::DirectInsert
        } else {
            InsertResult::ClipboardPaste
        };
        let mode_label = if expect_direct {
            "Win32 Edit DirectInsert (EM_REPLACESEL)"
        } else {
            "Win32 Edit ClipboardPaste (ASR_NATIVE_EDIT_INSERT=0)"
        };

        let _clipboard = ClipboardCleanup {
            original: Some(clipboard::snapshot().unwrap()),
            draft: "テスト入力 ",
            corrected: "テスト入力 ",
        };
        let monitor = InputMonitor::default();
        monitor.test_set_available(true);
        let (_tx, cancel) = watch::channel(false);

        // 1 warmup + 10 measured warm iterations (same call boundary as TakeSpan::Paste).
        let mut samples_ms = Vec::with_capacity(10);
        for iter in 0..11 {
            let checkpoint = monitor.checkpoint().unwrap();
            let started = Instant::now();
            let outcome = batch::insert_final(
                &backend,
                InjectionOptions::default(),
                "テスト入力 ",
                &target,
                &monitor,
                checkpoint,
                &cancel,
                batch::FinalGuard::Untouched,
            )
            .expect("insert_final");
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(outcome, expected_result, "iter {iter}");
            if iter > 0 {
                samples_ms.push(elapsed_ms);
            }
        }
        print_paste_span_summary(mode_label, &samples_ms);
    }));

    let _ = child.kill();
    let _ = child.wait();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
#[ignore = "interactive Windows GUI paste span benchmark: uses an isolated Chrome textarea and measures ClipboardPaste span; requires foreground focus"]
fn measure_chromium_paste_span_interactive() {
    use windows::Win32::{System::Com::*, UI::Accessibility::*};
    let fixture = tempfile::tempdir().unwrap();
    let page = fixture.path().join("paste_bench.html");
    std::fs::write(
        &page,
        "<title>ASR Paste Span Probe</title><textarea aria-label='ASR Paste Span Probe' autofocus></textarea>",
    )
    .unwrap();
    let mut child =
        std::process::Command::new("C:/Program Files/Google/Chrome/Application/chrome.exe")
            .arg(format!(
                "--user-data-dir={}",
                fixture.path().join("profile").display()
            ))
            .arg(format!(
                "--app=file:///{}",
                page.display().to_string().replace('\\', "/")
            ))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let _clipboard = ClipboardCleanup {
            original: Some(clipboard::snapshot().unwrap()),
            draft: "テスト入力 ",
            corrected: "テスト入力 ",
        };
        let _apartment = Apartment(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        let process_condition = automation
            .CreatePropertyCondition(
                UIA_ProcessIdPropertyId,
                &windows::core::VARIANT::from(child.id() as i32),
            )
            .unwrap();
        let root = automation.GetRootElement().unwrap();
        let mut browser = None;
        for _ in 0..50 {
            if let Ok(el) = root.FindFirst(TreeScope_Children, &process_condition) {
                browser = Some(el);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let browser = browser.expect("isolated browser window");
        let hwnd = browser.CurrentNativeWindowHandle().unwrap();
        let current_thread = windows::Win32::System::Threading::GetCurrentThreadId();
        let foreground_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let attached = AttachThreadInput(current_thread, foreground_thread, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
        let name = automation
            .CreatePropertyCondition(
                UIA_NamePropertyId,
                &windows::core::VARIANT::from("ASR Paste Span Probe"),
            )
            .unwrap();
        let edit_type = automation
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::core::VARIANT::from(UIA_EditControlTypeId.0),
            )
            .unwrap();
        let condition = automation.CreateAndCondition(&name, &edit_type).unwrap();
        let mut edit = None;
        for _ in 0..50 {
            if let Ok(el) = browser.FindFirst(TreeScope_Descendants, &condition) {
                edit = Some(el);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let edit = edit.expect("isolated textarea");
        edit.SetFocus().unwrap();
        thread::sleep(Duration::from_millis(200));

        let backend = PlatformBackend::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut target = None;
        while Instant::now() < deadline {
            if let Ok(captured) = backend.capture_target() {
                if captured.process_id == child.id() {
                    target = Some(captured);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        let target = target.expect(
            "Chromium textarea did not receive foreground focus within 10s (interactive foreground session required)",
        );

        let monitor = InputMonitor::default();
        monitor.test_set_available(true);
        let (_tx, cancel) = watch::channel(false);

        let mut samples_ms = Vec::with_capacity(10);
        for iter in 0..11 {
            let checkpoint = monitor.checkpoint().unwrap();
            let started = Instant::now();
            let outcome = batch::insert_final(
                &backend,
                InjectionOptions::default(),
                "テスト入力 ",
                &target,
                &monitor,
                checkpoint,
                &cancel,
                batch::FinalGuard::Untouched,
            )
            .expect("insert_final");
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(outcome, InsertResult::ClipboardPaste, "iter {iter}");
            if iter > 0 {
                samples_ms.push(elapsed_ms);
            }
        }
        print_paste_span_summary("Chromium textarea ClipboardPaste", &samples_ms);
    }));

    let _ = child.kill();
    let _ = child.wait();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
