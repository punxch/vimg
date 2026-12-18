mod command;
mod ffmpeg_tools;
mod process;
mod temporary;

// Prototype bisection (hwaccel-dt branch): mimalloc global allocator to
// distinguish Windows heap segment caching from a real per-job leak.
#[cfg(feature = "proto-mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use clap::Parser;

#[derive(Parser)]
#[command(version, about)]
enum Command {
    Authority(command::Authority),
    Vcs(command::Vcs),
    Join(command::Join),
    Extract(command::Extract),
    Serve(command::Serve),
    Send(command::Send),
    Probe(command::Probe),
    Preview(command::Preview),
    PrintCompletions(command::PrintCompletions),
}

fn main() -> anyhow::Result<()> {
    let cmd = Command::parse();

    _ = ctrlc::set_handler(|| {
        command::stop_dds_listener();
        temporary::clean();
        std::process::exit(1);
    });

    let result = run(cmd);

    temporary::clean();

    result
}

fn run(cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Authority(c) => c.run()?,
        Command::Vcs(c) => c.run()?,
        Command::Join(c) => c.run()?,
        Command::Extract(c) => {
            let ex = c.run()?;
            for msg in ex.warnings {
                eprintln!("Warning: {msg}");
            }
        }
        Command::Serve(c) => c.run()?,
        Command::Send(c) => c.run()?,
        Command::Probe(c) => c.run()?,
        Command::Preview(c) => c.run()?,
        Command::PrintCompletions(c) => c.run(),
    }

    Ok(())
}
