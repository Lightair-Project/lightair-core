//! The cost of the video scopes on this machine's GPU: `cargo run --release --example scope_cost`
//! (optionally the frame's width and height).

fn main() {
    let args: Vec<u32> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let size = (args.first().copied().unwrap_or(1920), args.get(1).copied().unwrap_or(1080));
    match lightair_render::scopes::measure(size, 100) {
        Ok((one, all, fc)) => {
            println!("{}×{}: one scope {one:.2} ms, all four {all:.2} ms, false colour {fc:.2} ms", size.0, size.1)
        }
        Err(e) => eprintln!("no GPU: {e}"),
    }
}
