//! Files dropped on the window (v2.5.1): while an Android phone is
//! mirrored, an `.apk` is installed and any other file goes to the phone's
//! Download folder (`zenlink_android::files`). One file at a time, in a
//! background thread; the window shows a progress pill.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use zenlink_android::adb::{AdbClient, Target};
use zenlink_android::browse;
use zenlink_android::files::{self, Installed, Kind};

use crate::{i18n, show_toast, AppWindow, APP};

/// One dropped file and the phone it goes to.
struct Job {
    path: PathBuf,
    serial: String,
    transport_id: Option<u64>,
    device: String,
    /// A dropped folder: sent as a tree into Download.
    tree: bool,
}

fn queue(ui: &AppWindow) -> &'static Mutex<Sender<Job>> {
    static Q: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    Q.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            for job in rx {
                run(&weak, job);
            }
        });
        Mutex::new(tx)
    })
}

/// Sets the pill from any thread: `text` (empty hides it), `progress` 0..1.
fn pill(weak: &slint::Weak<AppWindow>, text: &str, progress: f32) {
    let text = text.to_string();
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            ui.set_transfer(text.into());
            ui.set_transfer_p(progress);
        }
    });
}

fn finished(weak: &slint::Weak<AppWindow>, t: String) {
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            ui.set_transfer("".into());
            ui.set_transfer_p(-1.0);
            show_toast(&ui, t);
        }
    });
}

fn run(weak: &slint::Weak<AppWindow>, job: Job) {
    let name = job
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size = std::fs::metadata(&job.path).map(|m| m.len()).unwrap_or(0);
    let kind = files::kind(&job.path);
    let start = match kind {
        Kind::Install => trf!("Installing {name}…", name = name),
        Kind::Copy => trf!("Sending {name}…", name = name),
    };
    pill(weak, &start, 0.0);
    let client = AdbClient::default();
    let target = match job.transport_id {
        Some(id) => Target::TransportId(id),
        None => Target::Serial(&job.serial),
    };
    let mut last = std::time::Instant::now();
    let w = weak.clone();
    // Its own copy: the folder branch below reports with its own total.
    let start_cur = start.clone();
    let mut progress = move |n: u64| {
        if last.elapsed().as_millis() >= 100 && size > 0 {
            last = std::time::Instant::now();
            pill(&w, &start_cur, (n as f64 / size as f64).min(1.0) as f32);
        }
    };
    let t = std::time::Instant::now();
    let device = &job.device;
    // A folder has no size until it is walked, and it is not an app: send the
    // tree to Download, where a single dropped file ends up too.
    if job.tree {
        let shown = start;
        let mut tree_progress = |done: u64, whole: u64| {
            if whole > 0 && (last.elapsed().as_millis() >= 100 || done == whole) {
                last = std::time::Instant::now();
                pill(weak, &shown, (done as f64 / whole as f64).min(1.0) as f32);
            }
        };
        let r = browse::push_tree(
            &client,
            &target,
            &job.path,
            "/sdcard/Download",
            &mut tree_progress,
            &std::sync::atomic::AtomicBool::new(false),
        );
        match r {
            Ok((folder, sent, skipped)) => {
                log::info!(
                    "drop: folder {} -> Download/{folder} ({sent} file(s)) on {device} in {:?}",
                    job.path.display(),
                    t.elapsed()
                );
                let mut t = trf!(
                    "Saved {sent} file(s) to {device} 鈥?Download/{folder}",
                    sent = sent,
                    device = device,
                    folder = folder
                );
                if !skipped.is_empty() {
                    t.push_str(&trf!(" ({n} name(s) skipped)", n = skipped.len()));
                }
                finished(weak, t);
            }
            Err(e) => {
                log::warn!("drop: folder {} failed: {e}", job.path.display());
                finished(weak, trf!("Could not send {name}: {e}", name = name, e = e));
            }
        }
        return;
    }
    match kind {
        Kind::Copy => match files::copy_to_download(&client, &target, &job.path, &mut progress) {
            Ok(saved) => {
                log::info!(
                    "drop: {} ({size} bytes) to Download/{saved} on {device} in {:?}",
                    job.path.display(),
                    t.elapsed()
                );
                finished(
                    weak,
                    trf!(
                        "Saved on {device} › Download: {saved}",
                        device = device,
                        saved = saved
                    ),
                );
            }
            Err(e) => {
                log::warn!("drop: {} failed: {e}", job.path.display());
                finished(weak, trf!("Could not send {name}: {e}", name = name, e = e));
            }
        },
        Kind::Install => {
            // The copy is most of the time; the install itself has no progress.
            let r = files::install_apk(&client, &target, &job.path, &mut progress);
            match r {
                Ok(Installed::Ok) => {
                    log::info!(
                        "drop: installed {} on {device} in {:?}",
                        job.path.display(),
                        t.elapsed()
                    );
                    finished(
                        weak,
                        trf!(
                            "{name} is installed on {device}.",
                            name = name,
                            device = device
                        ),
                    );
                }
                Ok(Installed::Failed(why)) => {
                    log::warn!("drop: install {} failed: {why}", job.path.display());
                    finished(
                        weak,
                        trf!("{name} was not installed: {why}", name = name, why = why),
                    );
                }
                Err(e) => {
                    log::warn!("drop: install {} failed: {e}", job.path.display());
                    finished(
                        weak,
                        trf!("{name} was not installed: {e}", name = name, e = e),
                    );
                }
            }
        }
    }
    pill(weak, "", -1.0);
}

/// The phone files go to: the one being mirrored, if any.
fn phone() -> Option<(String, Option<u64>, String)> {
    APP.with_borrow(|a| {
        a.android.as_ref()?;
        let d = a.apps_device.as_ref()?;
        Some((
            d.primary.serial.clone(),
            d.primary.transport_id,
            d.name.display.clone(),
        ))
    })
}

/// Watches the window for files dragged in from Explorer.
pub fn install(ui: &AppWindow) {
    install_ios(ui);
    let weak = ui.as_weak();
    ui.window().on_winit_window_event(move |_, ev| {
        let Some(ui) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        match ev {
            WindowEvent::HoveredFile(_) => {
                let apple = ui.get_screen().as_str() != "android";
                ui.set_drop_hover(true);
                ui.set_drop_apple(apple);
                ui.set_drop_ok(if apple {
                    ui.get_mode_active().as_str() == "apple"
                } else {
                    phone().is_some() || ui.get_drawer_files()
                });
                EventResult::PreventDefault
            }
            WindowEvent::HoveredFileCancelled => {
                ui.set_drop_hover(false);
                EventResult::PreventDefault
            }
            WindowEvent::DroppedFile(path) => {
                ui.set_drop_hover(false);
                drop_file(&ui, path.clone());
                EventResult::PreventDefault
            }
            _ => EventResult::Propagate,
        }
    });
}

fn drop_file(ui: &AppWindow, path: PathBuf) {
    // The Files drawer is open: the file or folder goes to the folder it shows,
    // structure and all.
    if crate::filewin::dropped(ui, &path) {
        return;
    }
    if ui.get_screen().as_str() != "android" {
        ios::dropped(ui, path);
        return;
    }
    let Some((serial, transport_id, device)) = phone() else {
        show_toast(
            ui,
            i18n::tr("Start mirroring an Android phone first, then drop the file here."),
        );
        return;
    };
    if path.is_dir() {
        // The drawer is closed, so there is no folder to drop into: send the
        // tree to Download, which is where a lone file goes too.
        let _ = queue(ui).lock().unwrap().send(Job {
            path,
            serial,
            transport_id,
            device,
            tree: true,
        });
        return;
    }
    if !path.is_file() {
        show_toast(ui, i18n::tr("That item cannot be sent."));
        return;
    }
    let _ = queue(ui).lock().unwrap().send(Job {
        path,
        serial,
        transport_id,
        device,
        tree: false,
    });
}

/// Registers the iPhone/iPad app picker's callbacks.
fn install_ios(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.on_files_pick(move |i| {
        if let Some(ui) = weak.upgrade() {
            ios::pick(&ui, i);
        }
    });
    let weak = ui.as_weak();
    ui.on_files_close(move || {
        if let Some(ui) = weak.upgrade() {
            ios::close(&ui);
        }
    });
}

/// iPhone/iPad (Apple Driver mode): the files go into the Documents folder of an app with
/// File Sharing (zenlink_apple::files).
mod ios {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::time::Duration;

    use slint::ComponentHandle;

    use super::pill;
    use crate::{app_letters, app_tint, i18n, show_toast, AppRow, AppWindow};

    thread_local! {
        /// Files waiting for the user to pick an app.
        static PENDING: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
        /// (bundle id, name) of the apps shown.
        static APPS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    }

    /// The File Sharing apps: (bundle id, name). `Err(None)`: no message to show.
    fn list_apps() -> Result<Vec<(String, String)>, Option<String>> {
        let udid = crate::apple::file_device().ok_or(None)?;
        crate::apple::block_on(zenlink_apple::files::sharing_apps(&udid)).map_err(|e| {
            log::warn!("files: app list failed: {e}");
            None
        })
    }

    /// Sends one file; `progress` gets 0..1.
    fn send(path: &std::path::Path, bundle: &str, progress: impl Fn(f32)) -> Result<(), String> {
        let udid = crate::apple::file_device().ok_or("no device")?;
        let t = std::time::Instant::now();
        let mut last = t;
        let saved = crate::apple::block_on(zenlink_apple::files::send(
            &udid,
            bundle,
            path,
            |sent, total| {
                if last.elapsed() >= Duration::from_millis(200) || sent == total {
                    last = std::time::Instant::now();
                    progress(if total > 0 {
                        sent as f32 / total as f32
                    } else {
                        0.0
                    });
                }
            },
        ))
        .inspect_err(|e| log::warn!("files: sending {} to {bundle} failed: {e}", path.display()))?;
        log::info!(
            "files: {} to {bundle}/Documents/{saved} in {:.1} s",
            path.display(),
            t.elapsed().as_secs_f32()
        );
        Ok(())
    }

    fn set_title(ui: &AppWindow) {
        let n = PENDING.with_borrow(Vec::len);
        let t = trf!("Send {n} file(s) to an app on the iPhone/iPad", n = n);
        ui.set_files_title(t.into());
    }

    fn list_error(m: Option<String>) -> String {
        if let Some(m) = m {
            return m;
        }
        i18n::tr("Could not read the iPhone/iPad apps. Check that the device is connected in Apple Driver mode and trusted.")
    }

    pub fn dropped(ui: &AppWindow, path: PathBuf) {
        if ui.get_mode_active().as_str() != "apple" {
            show_toast(
                ui,
                i18n::tr("Sending files to an iPhone/iPad needs Apple Driver mode (ZenLink Studio cannot)."),
            );
            return;
        }
        if !path.is_file() {
            // Android folders work now; the iPhone path goes through an app's
            // Documents folder one file at a time, so this is still the limit.
            show_toast(
                ui,
                i18n::tr("Folders cannot be sent to an iPhone/iPad yet: drop the files."),
            );
            return;
        }
        let first = PENDING.with_borrow_mut(|p| {
            p.push(path);
            p.len() == 1
        });
        set_title(ui);
        if !first || ui.get_files_open() {
            return;
        }
        ui.set_files_open(true);
        ui.set_files_busy(true);
        ui.set_files_apps(std::rc::Rc::new(slint::VecModel::<AppRow>::default()).into());
        ui.set_files_status(i18n::tr("Reading the iPhone/iPad apps…").into());
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let r = list_apps();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_files_busy(false);
                let apps = match r {
                    Ok(a) => a,
                    Err(m) => {
                        let m = list_error(m);
                        ui.set_files_status(m.into());
                        return;
                    }
                };
                let rows: Vec<AppRow> = apps
                    .iter()
                    .map(|(b, n)| AppRow {
                        name: n.as_str().into(),
                        sub: b.as_str().into(),
                        letter: app_letters(n).into(),
                        tint: app_tint(b),
                    })
                    .collect();
                let status = if rows.is_empty() {
                    i18n::tr("No app accepts files (File Sharing). Install e.g. VLC or Documents from the App Store.")
                } else {
                    i18n::tr(
                        "Pick an app: the files go to its folder and show in Files › On My iPhone.",
                    )
                };
                ui.set_files_status(status.into());
                APPS.with_borrow_mut(|a| *a = apps);
                ui.set_files_apps(std::rc::Rc::new(slint::VecModel::from(rows)).into());
            });
        });
    }

    pub fn close(ui: &AppWindow) {
        ui.set_files_open(false);
        PENDING.with_borrow_mut(Vec::clear);
    }

    pub fn pick(ui: &AppWindow, index: i32) {
        let Some((bundle, app)) = APPS.with_borrow(|a| a.get(index.max(0) as usize).cloned())
        else {
            return;
        };
        let paths = PENDING.with_borrow_mut(std::mem::take);
        ui.set_files_open(false);
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let total = paths.len();
            let mut sent = 0;
            let mut last_error = String::new();
            for (i, path) in paths.iter().enumerate() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let k = i + 1;
                let label = trf!(
                    "Sending {name} to {app} ({k}/{total})…",
                    name = name,
                    app = app,
                    k = k,
                    total = total
                );
                pill(&weak, &label, 0.0);
                match send(path, &bundle, |p| pill(&weak, &label, p)) {
                    Ok(()) => sent += 1,
                    Err(e) => last_error = e,
                }
            }
            pill(&weak, "", -1.0);
            let t = if sent == total {
                trf!(
                    "{sent} file(s) sent to {app}. Open {app} or Files › On My iPhone.",
                    sent = sent,
                    app = app
                )
            } else {
                trf!(
                    "{sent} of {total} file(s) sent to {app}. {last_error}",
                    sent = sent,
                    total = total,
                    app = app,
                    last_error = last_error
                )
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    show_toast(&ui, t);
                }
            });
        });
    }
}
