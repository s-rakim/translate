//! Compiles the overlay UI (ui/src/app.ts) with the TypeScript compiler from
//! node_modules into OUT_DIR, where src/app.rs embeds it.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=ui/src/app.ts");
    println!("cargo:rerun-if-changed=ui/tsconfig.json");
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let tsc = Path::new("node_modules/typescript/bin/tsc");
    if !tsc.exists() {
        panic!("TypeScript is missing: run `npm install` in this folder once, then build again.");
    }
    let status = Command::new("node")
        .arg(tsc)
        .args(["-p", "ui", "--outDir", &out])
        .status()
        .expect("could not run `node`: install Node.js (https://nodejs.org) and build again");
    if !status.success() {
        panic!("the TypeScript compiler reported errors in ui/src/app.ts (see above)");
    }
}
