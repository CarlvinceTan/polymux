// Ports apps/server/cmd/polymux/permissions.go: print what this machine lets
// Polymux control, and with `grant`, offer to fix what is missing.
use super::{Result, fail, read_answer};
use std::{ffi::OsString, fs::OpenOptions, process::Command};

pub(super) struct Item {
    name: String,
    ok: bool,
    detail: String,
    fix: Vec<String>,
}

pub(crate) fn run(args: &[OsString]) -> Result<()> {
    let grant = args.first().is_some_and(|arg| arg == "grant");
    if args.first().is_some() && !grant {
        return Err(fail("usage: polymux permissions [grant]"));
    }
    let items = items();
    if items.is_empty() {
        println!("Nothing to grant on this platform.");
        return Ok(());
    }
    render(&items);
    if items.iter().all(|item| item.ok) {
        return Ok(());
    }
    if !grant {
        println!("\nRun `polymux permissions grant` to fix what is missing.");
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        // macOS only lets the user grant these, in System Settings.
        for item in &items {
            if !item.ok && !item.fix.is_empty() {
                Command::new("/bin/sh")
                    .arg("-c")
                    .arg(&item.fix[0])
                    .status()?;
                println!(
                    "\nOpened {} in System Settings. Drag Polymux Server into the list, or use the Polymux app's Grant button.",
                    item.name
                );
                return Ok(());
            }
        }
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    grant_linux(&items)
}

fn render(items: &[Item]) {
    for item in items {
        let state = if item.ok { "granted" } else { "missing" };
        println!("{:<24} {:<8} {}", item.name, state, item.detail);
        if !item.ok {
            for step in &item.fix {
                println!("    {step}");
            }
        }
    }
}

/// Runs the missing items' commands after the user agrees, since they need root.
#[cfg(not(target_os = "macos"))]
fn grant_linux(items: &[Item]) -> Result<()> {
    let mut commands = Vec::new();
    let mut notes = Vec::new();
    for item in items.iter().filter(|item| !item.ok) {
        for step in &item.fix {
            if runnable(step) {
                commands.push(step.as_str());
            } else {
                notes.push(step.as_str());
            }
        }
    }
    if !commands.is_empty() {
        println!("\nThis will run, as you (sudo asks for your password):");
        for command in &commands {
            println!("  {command}");
        }
        print!("Continue? [y/N] ");
        let answer = read_answer();
        if answer != "y" && answer != "Y" {
            return Err(fail("nothing was changed"));
        }
        for command in &commands {
            let status = Command::new("/bin/sh").arg("-c").arg(command).status()?;
            if !status.success() {
                return Err(fail(format!("{command:?} failed: {status}")));
            }
        }
    }
    for note in notes {
        println!("Next: {note}");
    }
    Ok(())
}

fn runnable(step: &str) -> bool {
    step.starts_with("sudo ") || step.starts_with("printf ")
}

/// What gives a user input injection on Linux, as commands for a root shell.
#[cfg(not(target_os = "macos"))]
fn uinput_steps(user: &str) -> Vec<String> {
    const RULE: &str =
        r#"KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput""#;
    vec![
        format!("printf '%s\\n' '{RULE}' | sudo tee /etc/udev/rules.d/60-polymux-uinput.rules"),
        "sudo modprobe uinput".to_owned(),
        "sudo udevadm control --reload-rules && sudo udevadm trigger".to_owned(),
        format!("sudo usermod -aG input {user}"),
        "then log out and back in so the group applies".to_owned(),
    ]
}

#[cfg(target_os = "macos")]
fn items() -> Vec<Item> {
    let status = crate::privacy::check();
    let pane = |name: &str| {
        vec![format!(
            "open 'x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?{name}'"
        )]
    };
    vec![
        Item {
            name: "Full Disk Access".to_owned(),
            ok: status.full_disk_access(),
            detail: "protected folders".to_owned(),
            fix: pane("Privacy_AllFiles"),
        },
        Item {
            name: "Screen Recording".to_owned(),
            ok: status.screen_recording(),
            detail: "screen, windows and audio".to_owned(),
            fix: pane("Privacy_ScreenCapture"),
        },
        Item {
            name: "Accessibility".to_owned(),
            ok: status.accessibility(),
            detail: "reading and controlling apps".to_owned(),
            fix: pane("Privacy_Accessibility"),
        },
    ]
}

#[cfg(not(target_os = "macos"))]
fn items() -> Vec<Item> {
    vec![screen_item(), input_item()]
}

#[cfg(not(target_os = "macos"))]
fn session() -> String {
    if let Ok(kind) = std::env::var("XDG_SESSION_TYPE") {
        if !kind.is_empty() {
            return kind;
        }
    }
    let set = |name: &str| std::env::var(name).is_ok_and(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY") {
        return "wayland".to_owned();
    }
    if set("DISPLAY") {
        return "x11".to_owned();
    }
    String::new()
}

#[cfg(not(target_os = "macos"))]
fn screen_item() -> Item {
    match session().as_str() {
        "x11" => Item {
            name: "Screen capture".to_owned(),
            ok: true,
            detail: "X11 session; windows and the screen can be read".to_owned(),
            fix: Vec::new(),
        },
        "wayland" => {
            // Wayland asks the user through the desktop portal, once per app.
            let ok = Command::new("pgrep")
                .args(["-x", "xdg-desktop-portal"])
                .status()
                .is_ok_and(|status| status.success());
            Item {
                name: "Screen capture".to_owned(),
                ok,
                detail: "Wayland session; the desktop portal asks the first time".to_owned(),
                fix: if ok {
                    Vec::new()
                } else {
                    vec![
                        "install and start xdg-desktop-portal with the backend for your desktop"
                            .to_owned(),
                    ]
                },
            }
        }
        _ => Item {
            name: "Screen capture".to_owned(),
            ok: false,
            detail: "no graphical session; run Polymux inside a desktop session".to_owned(),
            fix: vec!["log in to a desktop, or start an X11 session".to_owned()],
        },
    }
}

#[cfg(not(target_os = "macos"))]
fn input_item() -> Item {
    if OpenOptions::new().write(true).open("/dev/uinput").is_ok() {
        return Item {
            name: "Keyboard and mouse".to_owned(),
            ok: true,
            detail: "/dev/uinput can be opened".to_owned(),
            fix: Vec::new(),
        };
    }
    let user = user_name().unwrap_or_else(|| "USER".to_owned());
    Item {
        detail: format!("/dev/uinput can't be opened by {user}"),
        fix: uinput_steps(&user),
        name: "Keyboard and mouse".to_owned(),
        ok: false,
    }
}

#[cfg(not(target_os = "macos"))]
fn user_name() -> Option<String> {
    let mut buffer = vec![0u8; 1024];
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let code = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() {
        return None;
    }
    let entry = unsafe { entry.assume_init() };
    if entry.pw_name.is_null() {
        return None;
    }
    unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
        .to_str()
        .ok()
        .map(str::to_owned)
}
