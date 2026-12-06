use std::{env, fs, path::PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let easylist_path = manifest_dir.join("lists/easylist.txt");
    let easyprivacy_path = manifest_dir.join("lists/easyprivacy.txt");
    println!("cargo:rerun-if-changed={}", easylist_path.display());
    println!("cargo:rerun-if-changed={}", easyprivacy_path.display());

    let easylist = fs::read_to_string(&easylist_path).expect("read easylist.txt");
    let easyprivacy = fs::read_to_string(&easyprivacy_path).expect("read easyprivacy.txt");
    let engine = adblock::Engine::from_rules(
        easylist.lines().chain(easyprivacy.lines()),
        adblock::lists::ParseOptions::default(),
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("bundled-adblock.dat"), engine.serialize())
        .expect("write bundled-adblock.dat");

    tauri_build::build();
}
