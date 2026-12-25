// Entry point: read frames from stdin, run the start frame's command once,
// write the finish frame, exit. Malformed input never panics — it finishes
// with an error HUD and diagnostics on stderr.
mod api;
mod basalt_monitor_view;
mod basalt_stats_view;
mod framing;
mod handlers;
mod menu_bar_view;
mod models_view;
mod monitor_view;
mod pc;
mod prefs;
mod protocol;
mod render;

use framing::{read_frame, write_frame};
use protocol::{ExtFrame, HostFrame, StartFrame};
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

fn finish_and_exit(stdout: &mut impl Write, hud: Option<String>) -> ! {
    let frame = ExtFrame::Finish { hud }.to_json().to_string();
    if let Err(e) = write_frame(stdout, frame.as_bytes()) {
        eprintln!("switchyard: could not write the finish frame: {e}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn main() {
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    loop {
        match read_frame(&mut stdin) {
            Ok(None) => {
                eprintln!("switchyard: stdin closed before a start frame");
                std::process::exit(1);
            }
            Ok(Some(body)) => match HostFrame::parse(&body) {
                Ok(HostFrame::Other { ty }) => eprintln!("switchyard: ignoring frame of type {ty}"),
                // Stray Screen/Event outside a run: nothing to route them to.
                Ok(HostFrame::Screen { .. }) | Ok(HostFrame::Event { .. }) => {}
                Ok(HostFrame::Stop { reason }) => {
                    eprintln!("switchyard: stop ({reason})");
                    std::process::exit(0);
                }
                Ok(HostFrame::Start(start)) => run(start, &mut stdin, &mut stdout),
                Err(e) => {
                    eprintln!("switchyard: {e}");
                    finish_and_exit(&mut stdout, Some(format!("❌ {e}")));
                }
            },
            Err(e) => {
                eprintln!("switchyard: {e}");
                finish_and_exit(&mut stdout, Some(format!("❌ {e}")));
            }
        }
    }
}

fn run(start: StartFrame, stdin: &mut io::Stdin, stdout: &mut impl Write) -> ! {
    let prefs = prefs::Prefs::from_values(&start.preferences);
    let data_folder = start.data_folder.as_deref().map(PathBuf::from);
    let transport = api::HttpTransport::new();
    let ctx = handlers::Ctx {
        prefs: &prefs,
        data_folder: data_folder.as_deref(),
        transport: &transport,
        wake_limit: Duration::from_secs(180),
        wake_poll: Duration::from_secs(2),
    };
    let hud = if handlers::is_view_command(&start.command) {
        run_view(&ctx, &start, stdin, stdout)
    } else {
        match handlers::dispatch(&ctx, &start) {
            Ok(h) => h,
            Err(m) => format!("❌ {m}"),
        }
    };
    finish_and_exit(stdout, Some(hud))
}

/// The view path: consume the remaining stdin frames through handlers::view_loop.
/// Finished/Stopped exit cleanly (the loop emitted any finish frame); a closed
/// stdin or a write error exits 1 with diagnostics on stderr.
fn run_view(
    ctx: &handlers::Ctx,
    start: &StartFrame,
    stdin: &mut io::Stdin,
    stdout: &mut impl Write,
) -> ! {
    let mut frames = stdin_frames(stdin);
    match handlers::view_loop(&mut frames, |input| handlers::view_dispatch(ctx, start, input), stdout) {
        Ok(handlers::ViewEnd::Finished) | Ok(handlers::ViewEnd::Stopped) => std::process::exit(0),
        Ok(handlers::ViewEnd::Closed) => {
            eprintln!("switchyard: stdin closed while a view was open");
            std::process::exit(1);
        }
        Err(m) => {
            eprintln!("switchyard: {m}");
            std::process::exit(1);
        }
    }
}

/// Iterator of parsed host frames over stdin. Read/parse errors go to stderr
/// and the frame is skipped; EOF ends the iterator.
fn stdin_frames<'a>(stdin: &'a mut io::Stdin) -> impl Iterator<Item = HostFrame> + 'a {
    std::iter::from_fn(|| loop {
        return match read_frame(stdin) {
            Ok(None) => None,
            Ok(Some(body)) => match HostFrame::parse(&body) {
                Ok(f) => Some(f),
                Err(e) => {
                    eprintln!("switchyard: {e}");
                    continue;
                }
            },
            Err(e) => {
                eprintln!("switchyard: {e}");
                None
            }
        };
    })
}