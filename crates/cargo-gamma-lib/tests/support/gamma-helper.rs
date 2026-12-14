// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::Write as _;

thread_local! {
    /// Whatever `eat` faulted in, kept alive so the pages stay resident until the process ends.
    static HELD: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn main() -> ! {
    let mut code = 0;

    for argument in std::env::args().skip(1) {
        let Some(directive) = argument.strip_prefix("--gamma-step=") else {
            continue;
        };

        if let Some(status) = step(directive) {
            code = status;
            break;
        }
    }

    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

fn step(directive: &str) -> Option<i32> {
    let (name, payload) = directive.split_once(':').unwrap_or((directive, ""));

    match name {
        "print" => {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{payload}");
            let _ = out.flush();
            None
        }
        "sleep" => {
            let ms = payload.parse().unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            None
        }
        "exit" => Some(payload.parse().unwrap_or(0)),
        "require-file" => {
            if std::path::Path::new(payload).is_file() {
                None
            } else {
                Some(1)
            }
        }
        "wait-file" => {
            let (path, timeout) = payload.split_once('|').unwrap_or((payload, "0"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout.parse().unwrap_or(0));

            while !std::path::Path::new(path).is_file() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            if std::path::Path::new(path).is_file() { None } else { Some(1) }
        }
        "write-env" => {
            let mut parts = payload.split('|');
            let file = parts.next().unwrap_or_default();
            let values: Vec<String> = parts.map(|name| std::env::var(name).unwrap_or_default()).collect();
            let _ = std::fs::write(file, values.join(" "));
            None
        }
        "write-le" => {
            let mut parts = payload.split('|');
            let file = std::env::var(parts.next().unwrap_or_default()).unwrap_or_default();
            let bytes: Vec<u8> = parts.flat_map(|word| word.parse::<u32>().unwrap_or(0).to_le_bytes()).collect();
            let _ = std::fs::write(file, bytes);
            None
        }
        "flood" => {
            let wanted: usize = payload.parse().unwrap_or(0);
            let line = [b'y'; 64];
            let mut out = std::io::stdout();
            let mut written = 0;

            while written < wanted {
                let _ = out.write_all(&line[..63]);
                let _ = out.write_all(b"\n");
                written += line.len();
            }

            let _ = out.flush();
            None
        }
        "touch" => {
            let _ = std::fs::write(payload, b"");
            None
        }
        // The grandchild the containment tests need: it outlives its parent deliberately, which is
        // the shape that leaves an orphan holding the scratch tree when a kill reaches only the
        // process it was aimed at.
        "spawn" => {
            let mut child = std::process::Command::new(std::env::current_exe().expect("the helper knows its own path"));

            for inner in payload.split('|') {
                let _ = child.arg(format!("--gamma-step={inner}"));
            }

            #[expect(clippy::zombie_processes, reason = "containment tests require a helper that outlives its parent")]
            let spawned = child.spawn().expect("the helper can start another copy of itself");
            let mut out = std::io::stdout();
            let _ = writeln!(out, "spawned {}", spawned.id());
            let _ = out.flush();
            None
        }
        // Touched a page at a time, because a ceiling is enforced against pages a process has
        // really faulted in rather than against an allocator's bookkeeping.
        "eat" => {
            let mib: usize = payload.parse().unwrap_or(0);
            let mut held = Vec::new();

            for _ in 0..mib {
                let mut block = vec![0_u8; 1024 * 1024];

                for at in (0..block.len()).step_by(4096) {
                    block[at] = 1;
                }

                held.push(block);
            }

            HELD.with(|slot| slot.borrow_mut().extend(held));
            None
        }
        "when-env" => match payload.split_once('|') {
            Some((name, inner)) if std::env::var_os(name).is_some() => step(inner),
            Some(_) => None,
            None => Some(97),
        },
        "when-arg" => match payload.split_once('|') {
            Some((target, inner)) if std::env::args().any(|arg| arg == target) => step(inner),
            Some(_) => None,
            None => Some(97),
        },
        _ => Some(97),
    }
}
