// Generate the executable's seed from the canonical, readable native files.
use std::{
    env, fs,
    io::{BufWriter, Write},
    path::Path,
    process::Command,
};

fn ordinary_vocabulary(out: &Path) {
    // tiktoken-rs =0.6.0 o200k_base has 199_998 ordinary ranks, 0..199_998
    // (exclusive). Rank 199_998 is absent; 199_999 and 200_018 are special.
    const COUNT: u32 = 199_998;
    let bpe = tiktoken_rs::o200k_base().expect("pinned o200k_base vocabulary");
    let mut packed = BufWriter::new(fs::File::create(out.join("o200k-ordinary.bin")).unwrap());
    packed.write_all(&COUNT.to_le_bytes()).unwrap();
    let mut single_bytes = [false; 256];
    let mut count = 0u32;
    // Missing/incompatible ranks panic in the public decoder, never truncate.
    // CoreBPE construction checks rank uniqueness; encoder keys are unique bytes.
    for token in bpe._decode_native_and_split((0..COUNT).collect()) {
        assert!(!token.is_empty(), "empty ordinary token");
        if token.len() == 1 {
            assert!(!single_bytes[token[0] as usize], "duplicate byte token");
            single_bytes[token[0] as usize] = true;
        }
        let len = u32::try_from(token.len()).expect("ordinary token length fits u32");
        packed.write_all(&len.to_le_bytes()).unwrap();
        packed.write_all(&token).unwrap();
        count = count
            .checked_add(1)
            .expect("ordinary vocabulary size overflow");
    }
    assert_eq!(count, COUNT, "incompatible ordinary vocabulary count");
    assert!(
        single_bytes.into_iter().all(|present| present),
        "missing byte token"
    );
    packed.flush().unwrap();
}

fn skip_derived_kb_entry(name: &str) -> bool {
    let mut parts = name.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("nodes"), Some(_), Some(entry), None)
            if matches!(
                entry,
                "outline.lean"
                    | "outline.full.lean"
                    | "outline.lean.meta.json"
                    | "outline.full.lean.meta.json"
                    | "node.meta.json"
                    | "node.meta.lock"
                    | "parent"
                    | "links-to"
                    | "linked-from"
            )
    )
}

fn walk(root: &Path, path: &Path, dirs: &mut String, files: &mut String, links: &mut String) {
    let name = path.strip_prefix(root).unwrap().to_str().unwrap();
    if skip_derived_kb_entry(name) {
        return;
    }
    println!("cargo:rerun-if-changed={}", path.display());
    let meta = fs::symlink_metadata(path).unwrap();
    if meta.is_symlink() {
        let target = fs::read_link(path).unwrap();
        links.push_str(&format!("({name:?}, {:?}),\n", target.to_str().unwrap()));
    } else if meta.is_dir() {
        dirs.push_str(&format!("{name:?},\n"));
        let mut children: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        children.sort();
        for child in children {
            walk(root, &child, dirs, files, links);
        }
    } else {
        assert!(meta.is_file(), "unsupported KB entry: {name}");
        files.push_str(&format!(
            "({name:?}, include_str!({:?})),\n",
            path.to_str().unwrap()
        ));
    }
}

fn watch_tree(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            watch_tree(&entry.unwrap().path());
        }
    }
}

fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

fn source_revision(root: &Path) -> Option<String> {
    let revision = git_output(root, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_owned();
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    if !git_output(root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return None;
    }
    Some(revision)
}

fn sha256_slices(slices: &[&[u8]]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let total_len: u64 = slices.iter().map(|s| s.len() as u64).sum();
    let mut block = [0u8; 64];
    let mut used = 0usize;
    let compress = |state: &mut [u32; 8], chunk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    };
    for slice in slices {
        let mut rest = *slice;
        while !rest.is_empty() {
            let take = (64 - used).min(rest.len());
            block[used..used + take].copy_from_slice(&rest[..take]);
            used += take;
            rest = &rest[take..];
            if used == 64 {
                compress(&mut state, &block);
                used = 0;
            }
        }
    }
    block[used] = 0x80;
    used += 1;
    if used > 56 {
        block[used..].fill(0);
        compress(&mut state, &block);
        used = 0;
    }
    block[used..56].fill(0);
    block[56..].copy_from_slice(&(total_len * 8).to_be_bytes());
    compress(&mut state, &block);
    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

fn compile_graph_policy(root: &Path, out: &Path) -> String {
    let generated = root.join("build/graph-policy.c");
    let bridge = root.join("src/graph_policy_bridge.c");
    println!("cargo:rerun-if-changed={}", generated.display());
    assert!(
        generated.is_file(),
        "missing build/graph-policy.c; run sh scripts/build.sh"
    );
    let generated_bytes = fs::read(&generated).expect("read build/graph-policy.c");
    let bridge_bytes = fs::read(&bridge).expect("read src/graph_policy_bridge.c");
    let digest = sha256_slices(&[&generated_bytes, &bridge_bytes]);

    let obj = out.join("graph_policy_bridge.o");
    let lib = out.join("libgraph_policy.a");
    let status = Command::new("clang")
        .args(["-std=c11", "-O3", "-fPIC", "-fvisibility=hidden", "-c"])
        .arg(&bridge)
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("run clang for Bend graph policy");
    assert!(status.success(), "clang failed to compile Bend graph policy");

    if lib.exists() {
        fs::remove_file(&lib).expect("remove stale libgraph_policy.a");
    }
    let status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("run ar for libgraph_policy.a");
    assert!(status.success(), "ar failed to archive libgraph_policy.a");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=graph_policy");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=pthread");
        println!("cargo:rustc-link-lib=m");
    }
    digest
}

fn main() {
    let root = env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let root = Path::new(&root);
    let (mut dirs, mut files, mut links) = (String::new(), String::new(), String::new());
    for name in ["src", "laws", "scripts"] {
        watch_tree(&root.join(name));
    }
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        "AGENTS.md",
        "LICENSE",
        ".gitignore",
        "rust-toolchain.toml",
        "install-local.sh",
        "integrations/skills/sifttext-commit/SKILL.md",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(name).display());
    }
    if let Some(head) = git_output(&root, &["rev-parse", "--git-path", "HEAD"]) {
        println!(
            "cargo:rerun-if-changed={}",
            root.join(head.trim()).display()
        );
    }
    if let Some(reference) = git_output(&root, &["symbolic-ref", "--quiet", "HEAD"]) {
        if let Some(path) = git_output(&root, &["rev-parse", "--git-path", reference.trim()]) {
            println!(
                "cargo:rerun-if-changed={}",
                root.join(path.trim()).display()
            );
        }
    }
    let revision = source_revision(&root).unwrap_or_default();
    println!("cargo:rustc-env=SIFTTEXT_SOURCE_REVISION={revision}");
    for name in ["nodes", "trees"] {
        walk(root, &root.join(name), &mut dirs, &mut files, &mut links);
    }
    let out = fs::canonicalize(env::var_os("OUT_DIR").unwrap()).unwrap();
    let graph_policy_sha = compile_graph_policy(root, &out);
    println!("cargo:rustc-env=SIFTTEXT_GRAPH_POLICY_SHA256={graph_policy_sha}");
    ordinary_vocabulary(&out);
    // Pin the physical build location; runtime must not follow later target symlink edits.
    println!(
        "cargo:rustc-env=SIFTTEXT_BUILD_BIN_DIR={}",
        out.ancestors().nth(3).unwrap().display()
    );
    fs::write(
        out.join("native_kb.rs"),
        format!("const DIRS: &[&str] = &[{dirs}];\nconst FILES: &[(&str, &str)] = &[{files}];\nconst LINKS: &[(&str, &str)] = &[{links}];\n"),
    ).unwrap();
}
