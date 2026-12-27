//! swarmy: mission control for Claude Code agents.

use clap::Parser;

/// With musl's own allocator the dashboard's memory keeps growing under a busy day's load, with
/// about 9 MB in use; with mimalloc it levels off (numbers and their limits in AGENTS.md). The 32-bit ARM builds keep musl's: not measured there, and little memory to spare.
#[cfg(all(target_env = "musl", target_pointer_width = "64"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // mimalloc asks for huge pages, and some systems give them to everyone: then a few live
    // bytes keep 2 MB in memory (315 MB against 158 on the same load). Where the kernel refuses,
    // only memory is lost.
    #[cfg(target_os = "linux")]
    let _ = rustix::thread::disable_transparent_huge_pages(true);
    let cli = swarmy::cli::Cli::parse();
    if let Err(e) = swarmy::cli::run(cli) {
        // Broken pipe (`swarmy report | head`) is not an error.
        if e.chain().any(|c| {
            c.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
        }) {
            std::process::exit(0);
        }
        match swarmy::errors::code_of(&e) {
            Some(code) => eprintln!("swarmy: {e:#} [{code}]"),
            None => eprintln!("swarmy: {e:#}"),
        }
        std::process::exit(1);
    }
}
