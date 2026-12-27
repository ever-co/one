//! Runs every scene and prints everything that crossed the border of the core. CI builds this for
//! WebAssembly and compares the output with `fixtures/traces` (`tools/check-gateway-traces.mjs`), which
//! `tests/scenes.rs` compares with a native run (A-H67-1).
#![allow(clippy::print_stdout, reason = "the output is the purpose")]

#[path = "../tests/world/mod.rs"]
mod world;

fn main() {
    for (name, scene) in world::scenes::SCENES {
        let mut w = world::World::new();
        scene(&mut w);
        print!("{{\"scene\":\"{name}\"}}\n{}", w.record());
    }
}
