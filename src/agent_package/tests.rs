use super::abi::{HostPlatform, check_host_compatibility, verify_object_headers};
use super::catalog::{Catalog, user_recipes_dir};
use super::embedded::load_embedded_recipes;
use super::extract::{ExtractLimits, extract_artifact};
use super::recipe::{
    ArchiveFormat, ArtifactDecl, CpuArch, Layout, LinuxLibc, OsVersion, RecipeSource, parse_recipe,
};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn minimal_valid_recipe_toml() -> &'static str {
    r#"schema_version = 1
name = "fixture-agent"
version = "1.0.0"
acp = true
state_paths = [".config/fixture"]
reserved_env = ["FIXTURE_RESERVED"]
hosts = ["Api.Example.COM"]
default_auth = "api-key"

[components]
fixture = "1.0.0"

[entrypoints]
interactive = ["bin/fixture", "--headless"]
acp = ["bin/fixture", "--acp"]

[launch.env]
FIXTURE_MODE = "1"

[requires]
runtime_env = ["FIXTURE_RUNTIME"]

[auth.api-key.broker]
host = "api.example.com"
header = "authorization"
env = "FIXTURE_API_KEY"
endpoint_env = "FIXTURE_BASE_URL"
placeholder = "sk-devcroft-{}"

[[platforms.linux-aarch64.artifacts]]
url = "https://example.invalid/fixture-linux-aarch64.tar.gz"
sha256 = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
layout = "archive"
archive_format = "tar.gz"
arch = "aarch64"
min_os = "2.35"
libc = "gnu"

[[platforms.macos-arm64.artifacts]]
url = "https://example.invalid/fixture-macos-arm64.tar.gz"
sha256 = "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
layout = "archive"
archive_format = "tar.gz"
arch = "aarch64"
min_os = "13.0"
"#
}

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devcroft-agent-pkg-unit-{tag}-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn embedded_recipes_load_and_validate() {
    let recipes = load_embedded_recipes().expect("embedded recipes must parse and validate");
    let names: Vec<(&str, &str)> = recipes
        .iter()
        .map(|r| (r.name.as_str(), r.version.as_str()))
        .collect();
    // By name only: `gen-agent-recipes.py --bump` moves versions
    // (`add-agent-recipe-bump`).
    for name in ["goose", "opencode", "claude-code"] {
        assert!(names.iter().any(|(n, _)| *n == name), "{name} not embedded");
    }
    for r in recipes {
        assert_eq!(r.source, RecipeSource::Embedded);
    }
}

#[test]
fn validation_rejects_bad_names_paths_checksums_layouts_and_env() {
    let user_src = RecipeSource::User("/tmp/bad-recipe.toml".into());
    let base = minimal_valid_recipe_toml();

    // Unknown recipe name shapes.
    for bad in ["\"BadName\"", "\"a/b\"", "\"-bad\"", "\"\""] {
        let txt = base.replace("\"fixture-agent\"", bad);
        let err = parse_recipe(&txt, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }

    // Bad state_paths.
    for bad in ["[\"/etc/passwd\"]", "[\"../escape\"]", "[\".\"]", "[\"\"]"] {
        let txt = base.replace("[\".config/fixture\"]", bad);
        let err = parse_recipe(&txt, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }

    // Escaping argv[0] entrypoint fails at layer config naming the file & entry.
    let esc = base.replace("\"bin/fixture\"", "\"../../bin/sh\"");
    let err = parse_recipe(&esc, user_src.clone()).unwrap_err();
    assert_eq!(err.layer(), "config");
    assert!(err.to_string().contains("/tmp/bad-recipe.toml"));
    assert!(err.to_string().contains("interactive"));

    // User recipe without checksum names file and artifact URL.
    let no_sha = base.replace(
        "sha256 = \"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n",
        "",
    );
    let err = parse_recipe(&no_sha, user_src.clone()).unwrap_err();
    assert_eq!(err.layer(), "config");
    let msg = err.to_string();
    assert!(msg.contains("/tmp/bad-recipe.toml"), "{msg}");
    assert!(msg.contains("fixture-linux-aarch64.tar.gz"), "{msg}");

    // Unimplemented layout rejected before download at layer config.
    let bad_layout = base.replace("layout = \"archive\"", "layout = \"nix-flake\"");
    let err = parse_recipe(&bad_layout, user_src.clone()).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");

    // Unknown layout field or unknown top-level field rejected.
    let unknown = format!("{base}\nunexpected_key = true\n");
    let err = parse_recipe(&unknown, user_src.clone()).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");

    // Forbidden launch.env variables (PATH, XDG_*, LD_*, DYLD_*, reserved, runtime_env, broker).
    for bad_key in [
        "PATH",
        "HOME",
        "XDG_CONFIG_HOME",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "FIXTURE_RESERVED",
        "FIXTURE_RUNTIME",
        "FIXTURE_API_KEY",
        "FIXTURE_BASE_URL",
    ] {
        let txt = base.replace("FIXTURE_MODE = \"1\"", &format!("{bad_key} = \"x\""));
        let err = parse_recipe(&txt, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad_key}: {err}");
    }

    // Forbidden search path in requires.runtime_env.
    for search_var in ["PYTHONPATH", "PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"] {
        let txt = base.replace(
            "runtime_env = [\"FIXTURE_RUNTIME\"]",
            &format!("runtime_env = [\"{search_var}\"]"),
        );
        let err = parse_recipe(&txt, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{search_var}: {err}");
    }

    // default_auth restricted to only one platform when two platforms exist -> config error.
    let restricted_default = base.replace(
        "[auth.api-key.broker]",
        "[auth.api-key]\nplatforms = [\"macos-arm64\"]\n\n[auth.api-key.broker]",
    );
    let err = parse_recipe(&restricted_default, user_src).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
}

#[test]
fn canonical_object_id_and_recipe_digest_vectors_and_staleness() {
    let base_text = minimal_valid_recipe_toml();
    let loaded = parse_recipe(base_text, RecipeSource::Embedded).unwrap();
    let resolved = loaded.resolve("macos-arm64", None).unwrap();

    let obj_id = resolved.object_id();
    let digest = resolved.recipe_digest();

    // Pinned golden vectors so accidental serialization drift is caught.
    assert_eq!(
        obj_id,
        "fdae908c93a0f6b8b83fbb5bd6b5e7187f4b3c2ac4c8852861ace37fc95241b5"
    );
    assert_eq!(
        digest,
        "2e33b94158f1ff12bb531526b1379bba70bd162b70bd8fab8229081d388727da"
    );

    // Changing hosts / launch.env / reserved_env keeps object_id identical,
    // while changing recipe_digest (policy staleness without re-download).
    let hosts_changed = parse_recipe(
        &base_text.replace("Api.Example.COM", "api.other.com"),
        RecipeSource::Embedded,
    )
    .unwrap()
    .resolve("macos-arm64", None)
    .unwrap();
    assert_eq!(hosts_changed.object_id(), obj_id);
    assert_ne!(hosts_changed.recipe_digest(), digest);

    let launch_changed = parse_recipe(
        &base_text.replace("FIXTURE_MODE = \"1\"", "FIXTURE_MODE = \"2\""),
        RecipeSource::Embedded,
    )
    .unwrap()
    .resolve("macos-arm64", None)
    .unwrap();
    assert_eq!(launch_changed.object_id(), obj_id);
    assert_ne!(launch_changed.recipe_digest(), digest);

    let reserved_changed = parse_recipe(
        &base_text.replace("FIXTURE_RESERVED", "FIXTURE_RESERVED2"),
        RecipeSource::Embedded,
    )
    .unwrap()
    .resolve("macos-arm64", None)
    .unwrap();
    assert_eq!(reserved_changed.object_id(), obj_id);
    assert_ne!(reserved_changed.recipe_digest(), digest);

    // Lowercasing vs original host spelling hashes identically after canonicalization.
    let hosts_case = parse_recipe(
        &base_text.replace("Api.Example.COM", "api.example.com"),
        RecipeSource::Embedded,
    )
    .unwrap()
    .resolve("macos-arm64", None)
    .unwrap();
    assert_eq!(hosts_case.recipe_digest(), digest);
}

#[test]
fn xdg_config_home_isolates_user_recipes() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = scratch_dir("xdg-recipes");
    let home_dir = dir.join("fake-home");
    let default_agents = home_dir.join(".config/devcroft/agents");
    let xdg_dir = dir.join("custom-xdg");
    let xdg_agents = xdg_dir.join("devcroft/agents");
    std::fs::create_dir_all(&default_agents).unwrap();
    std::fs::create_dir_all(&xdg_agents).unwrap();

    let default_only = minimal_valid_recipe_toml().replace("fixture-agent", "default-only-agent");
    let xdg_only = minimal_valid_recipe_toml().replace("fixture-agent", "xdg-only-agent");
    std::fs::write(default_agents.join("default-only.toml"), default_only).unwrap();
    std::fs::write(xdg_agents.join("xdg-only.toml"), xdg_only).unwrap();

    let prev_home = std::env::var_os("HOME");
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    // SAFETY: serialized under ENV_LOCK inside unit tests.
    unsafe {
        std::env::set_var("HOME", &home_dir);
        std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
    }

    let resolved_dir = user_recipes_dir().unwrap();
    assert_eq!(resolved_dir, xdg_agents);
    let catalog = Catalog::load().unwrap();
    let names = catalog.recipe_names();
    assert!(names.contains(&"xdg-only-agent".to_string()));
    assert!(!names.contains(&"default-only-agent".to_string()));
    let loaded = catalog.find("xdg-only-agent", None).unwrap();
    assert!(
        matches!(loaded.source, RecipeSource::User(ref p) if p == &xdg_agents.join("xdg-only.toml"))
    );

    // SAFETY: restoring previous environment variables under ENV_LOCK.
    unsafe {
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pre_download_host_compatibility_refuses_older_glibc_and_wrong_os_at_config() {
    let loaded = parse_recipe(minimal_valid_recipe_toml(), RecipeSource::Embedded).unwrap();

    // Unsupported platform refuses before download naming recipe and platform.
    let err = loaded.resolve("linux-x86_64", None).unwrap_err();
    assert_eq!(err.layer(), "config");
    assert!(err.to_string().contains("linux-x86_64"));

    // Declared min glibc 2.35 vs host glibc 2.31 -> fails at config.
    let linux_res = loaded.resolve("linux-aarch64", None).unwrap();
    let older_glibc = HostPlatform {
        platform_id: "linux-aarch64".to_string(),
        arch: CpuArch::Aarch64,
        os_version: OsVersion {
            major: 2,
            minor: 31,
            patch: 0,
        },
        linux_libc: Some(LinuxLibc::Gnu),
    };
    let err = check_host_compatibility(&linux_res, &older_glibc).unwrap_err();
    assert_eq!(err.layer(), "config");
    let msg = err.to_string();
    assert!(msg.contains("2.35") && msg.contains("2.31"), "{msg}");

    // Newer host glibc passes.
    let newer_glibc = HostPlatform {
        os_version: OsVersion {
            major: 2,
            minor: 39,
            patch: 0,
        },
        ..older_glibc.clone()
    };
    assert!(check_host_compatibility(&linux_res, &newer_glibc).is_ok());

    // Musl host rejected for gnu artifact.
    let musl_host = HostPlatform {
        linux_libc: Some(LinuxLibc::Musl),
        ..older_glibc
    };
    let err = check_host_compatibility(&linux_res, &musl_host).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");

    // Older macOS rejected.
    let mac_res = loaded.resolve("macos-arm64", None).unwrap();
    let old_mac = HostPlatform {
        platform_id: "macos-arm64".to_string(),
        arch: CpuArch::Aarch64,
        os_version: OsVersion {
            major: 12,
            minor: 7,
            patch: 0,
        },
        linux_libc: None,
    };
    let err = check_host_compatibility(&mac_res, &old_mac).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
    assert!(
        err.to_string().contains("13.0") && err.to_string().contains("12.7"),
        "{err}"
    );
}

#[test]
fn header_checks_refuse_escaping_entrypoint_fat_macho_minos_and_glibc_version_r() {
    let loaded = parse_recipe(minimal_valid_recipe_toml(), RecipeSource::Embedded).unwrap();
    let mac_res = loaded.resolve("macos-arm64", None).unwrap();
    let linux_res = loaded.resolve("linux-aarch64", None).unwrap();

    // 1. Escaping argv[0] symlink.
    let dir = scratch_dir("hdr-escape");
    let content = dir.join("content");
    std::fs::create_dir_all(content.join("bin")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", content.join("bin/fixture")).unwrap();
    let err = verify_object_headers(&content, &mac_res).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("outside") || err.to_string().contains("interactive"));
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Universal/Fat Mach-O refused.
    let dir = scratch_dir("hdr-fat-macho");
    let content = dir.join("content");
    std::fs::create_dir_all(content.join("bin")).unwrap();
    std::fs::write(content.join("bin/fixture"), synthetic_fat_macho()).unwrap();
    let err = verify_object_headers(&content, &mac_res).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(
        err.to_string().contains("universal") || err.to_string().contains("fat"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // 3. Thin Mach-O 64 with LC_BUILD_VERSION minos 15.0 against declared 13.0 refused.
    let dir = scratch_dir("hdr-macho-minos");
    let content = dir.join("content");
    std::fs::create_dir_all(content.join("bin")).unwrap();
    std::fs::write(
        content.join("bin/fixture"),
        synthetic_macho64(object::macho::CPU_TYPE_ARM64, 15 << 16), // minos 15.0 (major << 16 | minor)
    )
    .unwrap();
    let err = verify_object_headers(&content, &mac_res).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(
        err.to_string().contains("15.0") && err.to_string().contains("13.0"),
        "{err}"
    );

    // Matching minos 13.0 succeeds.
    std::fs::write(
        content.join("bin/fixture"),
        synthetic_macho64(object::macho::CPU_TYPE_ARM64, 13 << 16),
    )
    .unwrap();
    verify_object_headers(&content, &mac_res).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    // 4. Synthetic ELF64 .node module requiring GLIBC_2.39 against declared 2.35 refused.
    let dir = scratch_dir("hdr-elf-glibc");
    let content = dir.join("content");
    std::fs::create_dir_all(content.join("bin")).unwrap();
    std::fs::write(
        content.join("bin/fixture"),
        synthetic_elf64_with_verneed(object::elf::EM_AARCH64, b"GLIBC_2.35\0"),
    )
    .unwrap();
    // Clean entrypoint passes.
    verify_object_headers(&content, &linux_res).unwrap();
    // Add native `.node` requiring GLIBC_2.39 -> must fail naming module + 2.39 + 2.35.
    std::fs::write(
        content.join("addon.node"),
        synthetic_elf64_with_verneed(object::elf::EM_AARCH64, b"GLIBC_2.39\0"),
    )
    .unwrap();
    let err = verify_object_headers(&content, &linux_res).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    let msg = err.to_string();
    assert!(msg.contains("addon.node"), "{msg}");
    assert!(msg.contains("2.39") && msg.contains("2.35"), "{msg}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extract_single_binary_tar_gz_and_zip_safely_and_refuse_escapes_and_bombs() {
    let dir = scratch_dir("extract");

    // 1. Sentinel single binary is never executed and gets 0o755.
    let sentinel_marker = dir.join("sentinel-ran");
    let script = format!("#!/bin/sh\ntouch {}\n", sentinel_marker.display());
    let payload = dir.join("sentinel.bin");
    std::fs::write(&payload, script.as_bytes()).unwrap();
    let art = ArtifactDecl {
        url: "https://example.invalid/s".into(),
        sha256: "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
        layout: Layout::SingleBinary,
        dest: Some("bin/agent".into()),
        arch: CpuArch::Aarch64,
        min_os: OsVersion::parse("13.0").unwrap(),
        libc: None,
        macos_signature: None,
        npm: None,
        omit_files: Vec::new(),
    };
    let out = dir.join("out-single");
    extract_artifact(&art, &payload, &out, ExtractLimits::default()).unwrap();
    assert!(!sentinel_marker.exists());
    assert!(out.join("bin/agent").is_file());
    assert_eq!(
        std::fs::metadata(out.join("bin/agent"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );

    // 2. tar.gz traversal / symlink escape / FIFO / setuid refusals.
    for (label, tar_entry) in [
        (
            "abs",
            build_tar_bytes(&[(b"/tmp/evil", b'0', 0o644, b"x", b"")]),
        ),
        (
            "dotdot",
            build_tar_bytes(&[(b"../evil", b'0', 0o644, b"x", b"")]),
        ),
        (
            "symlink-escape",
            build_tar_bytes(&[(b"bin/link", b'2', 0o777, b"", b"../../host")]),
        ),
        (
            "fifo",
            build_tar_bytes(&[(b"bin/pipe", b'6', 0o644, b"", b"")]),
        ),
        (
            "setuid",
            build_tar_bytes(&[(b"bin/suid", b'0', 0o4755, b"x", b"")]),
        ),
    ] {
        let gz_path = dir.join(format!("bad-{label}.tar.gz"));
        write_gzip(&gz_path, &tar_entry);
        let tar_art = ArtifactDecl {
            layout: Layout::Archive(ArchiveFormat::TarGz),
            dest: None,
            ..art.clone()
        };
        let err = extract_artifact(
            &tar_art,
            &gz_path,
            &dir.join(format!("out-{label}")),
            ExtractLimits::default(),
        )
        .unwrap_err();
        assert_eq!(err.layer(), "provider", "{label}: {err}");
    }

    // 3. zip ratio bomb under max_expanded_bytes trips max_entry_ratio limit.
    let bomb_data = vec![0u8; 256 * 1024];
    let bomb_zip = build_zip_bytes("bomb.bin", &bomb_data, 0o100644 << 16, true);
    let bomb_path = dir.join("bomb.zip");
    std::fs::write(&bomb_path, &bomb_zip).unwrap();
    let zip_art = ArtifactDecl {
        layout: Layout::Archive(ArchiveFormat::Zip),
        dest: None,
        ..art.clone()
    };
    let limits = ExtractLimits {
        max_expanded_bytes: 1024 * 1024,
        max_entry_ratio: 50,
        max_total_ratio: 50,
        ratio_grace_bytes: 32 * 1024,
        ..ExtractLimits::default()
    };
    let err = extract_artifact(&zip_art, &bomb_path, &dir.join("out-bomb"), limits).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("ratio"), "{err}");

    // 4. Legitimate ~128 KiB moderately compressible tar.gz extracts cleanly,
    // while a tar.gz zero bomb under max_expanded_bytes trips ratio limit.
    let mut mixed_data = Vec::with_capacity(128 * 1024);
    for i in 0u32..(32 * 1024) {
        mixed_data.extend_from_slice(&i.wrapping_mul(2654435761).to_le_bytes());
    }
    let legit_tar = build_tar_bytes(&[(b"bin/tool", b'0', 0o755, &mixed_data, b"")]);
    let legit_gz = dir.join("legit.tar.gz");
    write_gzip(&legit_gz, &legit_tar);
    let tar_art = ArtifactDecl {
        layout: Layout::Archive(ArchiveFormat::TarGz),
        dest: None,
        ..art
    };
    let legit_out = dir.join("out-legit");
    extract_artifact(&tar_art, &legit_gz, &legit_out, ExtractLimits::default()).unwrap();
    assert_eq!(
        std::fs::read(legit_out.join("bin/tool")).unwrap(),
        mixed_data
    );

    let tar_bomb = build_tar_bytes(&[(b"bomb.bin", b'0', 0o644, &bomb_data, b"")]);
    let tar_bomb_gz = dir.join("bomb.tar.gz");
    write_gzip(&tar_bomb_gz, &tar_bomb);
    let err =
        extract_artifact(&tar_art, &tar_bomb_gz, &dir.join("out-tar-bomb"), limits).unwrap_err();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("ratio"), "{err}");

    let _ = std::fs::remove_dir_all(dir);
}

// ---------- Synthetic binary & archive builders for deterministic unit tests ----------

fn synthetic_fat_macho() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    b.extend_from_slice(&2u32.to_be_bytes()); // nfat_arch = 2
    for _ in 0..2 {
        b.extend_from_slice(&0x0100_000Cu32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&4096u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&12u32.to_be_bytes());
    }
    b.resize(4096, 0);
    b
}

fn synthetic_macho64(cputype: u32, minos: u32) -> Vec<u8> {
    let cmdsize = 24u32; // sizeof(BuildVersionCommand) with ntools = 0
    let mut b = Vec::with_capacity(32 + cmdsize as usize);
    b.extend_from_slice(&0xFEED_FACFu32.to_le_bytes()); // MH_MAGIC_64
    b.extend_from_slice(&cputype.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    b.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
    b.extend_from_slice(&1u32.to_le_bytes()); // ncmds
    b.extend_from_slice(&cmdsize.to_le_bytes()); // sizeofcmds
    b.extend_from_slice(&0u32.to_le_bytes()); // flags
    b.extend_from_slice(&0u32.to_le_bytes()); // reserved

    // LC_BUILD_VERSION
    b.extend_from_slice(&object::macho::LC_BUILD_VERSION.to_le_bytes());
    b.extend_from_slice(&cmdsize.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes()); // PLATFORM_MACOS
    b.extend_from_slice(&minos.to_le_bytes());
    b.extend_from_slice(&minos.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // ntools
    b
}

fn synthetic_elf64_with_verneed(e_machine: u16, ver_str: &[u8]) -> Vec<u8> {
    // Layout:
    // [0..64]     Elf64_Ehdr
    // [64..128]   .shstrtab
    // [128..200]  .dynstr ("\0libc.so.6\0GLIBC_X.YY\0")
    // [200..232]  .gnu.version_r (Verneed + Vernaux, 16 + 16 = 32 bytes)
    // [232..]     4 Elf64_Shdr (64 bytes each): null, .dynstr, .gnu.version_r, .shstrtab
    let shstrtab = b"\0.dynstr\0.gnu.version_r\0.shstrtab\0";
    let mut dynstr = Vec::from(b"\0libc.so.6\0".as_slice());
    let ver_offset = dynstr.len() as u32;
    dynstr.extend_from_slice(ver_str);

    let dynstr_off = 128u64;
    let verneed_off = 200u64;
    let shdr_off = 232u64;

    let mut out = vec![0u8; 232 + 4 * 64];
    // Eh_ident
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out[18..20].copy_from_slice(&e_machine.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    out[40..48].copy_from_slice(&shdr_off.to_le_bytes()); // e_shoff
    out[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    out[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    out[60..62].copy_from_slice(&4u16.to_le_bytes()); // e_shnum
    out[62..64].copy_from_slice(&3u16.to_le_bytes()); // e_shstrndx

    out[64..64 + shstrtab.len()].copy_from_slice(shstrtab);
    out[dynstr_off as usize..dynstr_off as usize + dynstr.len()].copy_from_slice(&dynstr);

    // Elf64_Verneed (16 bytes at 200): vn_version=1, vn_cnt=1, vn_file=1 ("libc.so.6"), vn_aux=16, vn_next=0
    let vo = verneed_off as usize;
    out[vo..vo + 2].copy_from_slice(&1u16.to_le_bytes());
    out[vo + 2..vo + 4].copy_from_slice(&1u16.to_le_bytes());
    out[vo + 4..vo + 8].copy_from_slice(&1u32.to_le_bytes());
    out[vo + 8..vo + 12].copy_from_slice(&16u32.to_le_bytes());
    out[vo + 12..vo + 16].copy_from_slice(&0u32.to_le_bytes());

    // Elf64_Vernaux (16 bytes at 216): vna_hash=0, vna_flags=0, vna_other=2, vna_name=ver_offset, vna_next=0
    let ao = vo + 16;
    out[ao + 6..ao + 8].copy_from_slice(&2u16.to_le_bytes());
    out[ao + 8..ao + 12].copy_from_slice(&ver_offset.to_le_bytes());
    out[ao + 12..ao + 16].copy_from_slice(&0u32.to_le_bytes());

    let write_shdr = |buf: &mut [u8],
                      idx: usize,
                      name: u32,
                      stype: u32,
                      off: u64,
                      sz: u64,
                      link: u32,
                      info: u32| {
        let s = shdr_off as usize + idx * 64;
        buf[s..s + 4].copy_from_slice(&name.to_le_bytes());
        buf[s + 4..s + 8].copy_from_slice(&stype.to_le_bytes());
        buf[s + 24..s + 32].copy_from_slice(&off.to_le_bytes());
        buf[s + 32..s + 40].copy_from_slice(&sz.to_le_bytes());
        buf[s + 40..s + 44].copy_from_slice(&link.to_le_bytes());
        buf[s + 44..s + 48].copy_from_slice(&info.to_le_bytes());
    };
    write_shdr(
        &mut out,
        1,
        1,
        object::elf::SHT_STRTAB,
        dynstr_off,
        dynstr.len() as u64,
        0,
        0,
    );
    write_shdr(
        &mut out,
        2,
        9,
        object::elf::SHT_GNU_VERNEED,
        verneed_off,
        32,
        1,
        1,
    );
    write_shdr(
        &mut out,
        3,
        24,
        object::elf::SHT_STRTAB,
        64,
        shstrtab.len() as u64,
        0,
        0,
    );
    out
}

/// One tar entry: name, type flag, mode, body, link name.
type TarEntry<'a> = (&'a [u8], u8, u32, &'a [u8], &'a [u8]);

fn build_tar_bytes(entries: &[TarEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, kind, mode, body, linkname) in entries {
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name);
        let m = format!("{mode:07o}\0");
        hdr[100..108].copy_from_slice(m.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", body.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = *kind;
        hdr[157..157 + linkname.len()].copy_from_slice(linkname);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let csum = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(csum.as_bytes());
        out.extend_from_slice(&hdr);
        if !body.is_empty() {
            out.extend_from_slice(body);
            let pad = (512 - (body.len() % 512)) % 512;
            out.extend(std::iter::repeat_n(0u8, pad));
        }
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn write_gzip(path: &Path, raw: &[u8]) {
    let f = std::fs::File::create(path).unwrap();
    let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap();
}

fn build_zip_bytes(name: &str, data: &[u8], ext_attrs: u32, compress: bool) -> Vec<u8> {
    let mut crc_h = crc32fast::Hasher::new();
    crc_h.update(data);
    let crc = crc_h.finalize();

    let (method, payload) = if compress {
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(data).unwrap();
        (8u16, enc.finish().unwrap())
    } else {
        (0u16, data.to_vec())
    };

    let mut out = Vec::new();
    let local_off = out.len() as u32;
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&payload);

    let cd_off = out.len() as u32;
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&0x031Eu16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&ext_attrs.to_le_bytes());
    out.extend_from_slice(&local_off.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    let cd_size = (out.len() as u32) - cd_off;

    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn system_data_is_a_closed_macos_only_list_that_changes_the_digest() {
    let base = minimal_valid_recipe_toml();
    let user_src = RecipeSource::User("/tmp/system-data-recipe.toml".into());
    let with = |table: &str| {
        base.replace(
            "[auth.api-key.broker]",
            &format!("{table}\n\n[auth.api-key.broker]"),
        )
    };

    // Declared for macOS: merged into the macOS resolution, absent on Linux.
    let mac_only = with("[requires.macos-arm64]\nsystem_data = [\"icu\"]");
    let loaded = parse_recipe(&mac_only, user_src.clone()).unwrap();
    let mac = loaded.resolve("macos-arm64", None).unwrap();
    assert_eq!(mac.requires.system_data, vec!["icu".to_owned()]);
    assert!(
        loaded
            .resolve("linux-aarch64", None)
            .unwrap()
            .requires
            .system_data
            .is_empty()
    );
    assert_eq!(
        super::recipe::system_data_path("icu"),
        Some("/usr/share/icu")
    );

    // Declaring it changes the digest (a new policy); not declaring it keeps
    // the digest the previous release recorded (the golden vector above).
    let plain = parse_recipe(base, user_src.clone())
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert_ne!(mac.recipe_digest(), plain.recipe_digest());
    assert_eq!(mac.object_id(), plain.object_id());

    // A name outside the closed list, a path, the top-level table and a
    // Linux table are all refused at layer `config`.
    for bad in [
        "[requires.macos-arm64]\nsystem_data = [\"zoneinfo\"]",
        "[requires.macos-arm64]\nsystem_data = [\"/usr/share/icu\"]",
        "[requires.linux-aarch64]\nsystem_data = [\"icu\"]",
    ] {
        let err = parse_recipe(&with(bad), user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }
    let top = base.replace(
        "runtime_env = [\"FIXTURE_RUNTIME\"]",
        "runtime_env = [\"FIXTURE_RUNTIME\"]\nsystem_data = [\"icu\"]",
    );
    let err = parse_recipe(&top, user_src).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
    assert!(err.to_string().contains("macOS-only"), "{err}");
}

/// `add-claude-agent-recipe` 1.3: `temp_env` names variables the keeper sets
/// to the session's `TMPDIR`. Merged per platform, in the digest only when
/// declared, and refused for a name devcroft owns or another table sets.
#[test]
fn temp_env_names_variables_and_changes_the_digest_only_when_declared() {
    let base = minimal_valid_recipe_toml();
    let user_src = RecipeSource::User("/tmp/temp-env-recipe.toml".into());
    let with = |table: &str| {
        base.replace(
            "[auth.api-key.broker]",
            &format!("{table}\n\n[auth.api-key.broker]"),
        )
    };

    let mac_only = with("[requires.macos-arm64]\ntemp_env = [\"FIXTURE_TMPDIR\"]");
    let loaded = parse_recipe(&mac_only, user_src.clone()).unwrap();
    let mac = loaded.resolve("macos-arm64", None).unwrap();
    assert_eq!(mac.requires.temp_env, vec!["FIXTURE_TMPDIR".to_owned()]);
    let linux = loaded.resolve("linux-aarch64", None).unwrap();
    assert!(linux.requires.temp_env.is_empty());

    let plain = parse_recipe(base, user_src.clone())
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert_ne!(mac.recipe_digest(), plain.recipe_digest());
    assert_eq!(mac.object_id(), plain.object_id());
    assert_eq!(
        linux.recipe_digest(),
        parse_recipe(base, user_src.clone())
            .unwrap()
            .resolve("linux-aarch64", None)
            .unwrap()
            .recipe_digest()
    );

    // Allowed in the top-level table too, and merged with a platform's.
    let top = base.replace(
        "runtime_env = [\"FIXTURE_RUNTIME\"]",
        "runtime_env = [\"FIXTURE_RUNTIME\"]\ntemp_env = [\"FIXTURE_TOP\"]",
    );
    let both = top.replace(
        "[auth.api-key.broker]",
        "[requires.macos-arm64]\ntemp_env = [\"FIXTURE_TMPDIR\"]\n\n[auth.api-key.broker]",
    );
    let merged = parse_recipe(&both, user_src.clone())
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert_eq!(merged.requires.temp_env, ["FIXTURE_TMPDIR", "FIXTURE_TOP"]);

    // Names devcroft owns, invalid names, and names another table sets.
    for bad in [
        "TMPDIR",
        "TMP",
        "TEMP",
        "PATH",
        "HOME",
        "XDG_CACHE_HOME",
        "DYLD_INSERT_LIBRARIES",
        "1BAD",
        "FIXTURE_MODE",
        "FIXTURE_RESERVED",
        "FIXTURE_RUNTIME",
        "FIXTURE_API_KEY",
        "FIXTURE_BASE_URL",
    ] {
        let toml = with(&format!("[requires.macos-arm64]\ntemp_env = [\"{bad}\"]"));
        let err = parse_recipe(&toml, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }
}

/// `add-agent-bash-shell` 2.1: `shell_env` names variables that get the path
/// of the environment's `bash`. macOS platform tables only, in the digest only
/// when declared, and refused for a name devcroft owns or another table sets.
#[test]
fn shell_env_is_macos_only_and_changes_the_digest_only_when_declared() {
    let base = minimal_valid_recipe_toml();
    let user_src = RecipeSource::User("/tmp/shell-env-recipe.toml".into());
    let with = |table: &str| {
        base.replace(
            "[auth.api-key.broker]",
            &format!("{table}\n\n[auth.api-key.broker]"),
        )
    };
    let resolve = |toml: &str, platform: &str| {
        parse_recipe(toml, user_src.clone())
            .unwrap()
            .resolve(platform, None)
            .unwrap()
    };

    // A duplicate is dropped and the order is fixed, so neither changes the digest.
    let declared =
        with("[requires.macos-arm64]\nshell_env = [\"FIXTURE_SHELL_B\", \"FIXTURE_SHELL_A\"]");
    let reordered = with(
        "[requires.macos-arm64]\nshell_env = [\"FIXTURE_SHELL_A\", \"FIXTURE_SHELL_B\", \"FIXTURE_SHELL_A\"]",
    );
    let mac = resolve(&declared, "macos-arm64");
    assert_eq!(
        mac.requires.shell_env,
        ["FIXTURE_SHELL_A", "FIXTURE_SHELL_B"]
    );
    assert_eq!(
        mac.recipe_digest(),
        resolve(&reordered, "macos-arm64").recipe_digest()
    );

    let plain = resolve(base, "macos-arm64");
    assert_ne!(mac.recipe_digest(), plain.recipe_digest());
    assert_eq!(mac.object_id(), plain.object_id());
    let linux = resolve(&declared, "linux-aarch64");
    assert!(linux.requires.shell_env.is_empty());
    assert_eq!(
        linux.recipe_digest(),
        resolve(base, "linux-aarch64").recipe_digest()
    );
    // An undeclared field isn't written to the record either.
    assert!(
        !serde_json::to_string(&plain.requires)
            .unwrap()
            .contains("shell_env")
    );

    for (bad, why) in [
        ("SHELL", "may not name"),
        ("ENV", "may not name"),
        ("BASH_ENV", "may not name"),
        ("bash_env", "may not name"),
        ("TMPDIR", "may not name"),
        ("TMP", "may not name"),
        ("TEMP", "may not name"),
        ("PATH", "may not name"),
        ("HOME", "may not name"),
        ("DEVCROFT_NS", "may not name"),
        ("XDG_CACHE_HOME", "may not name"),
        ("LD_PRELOAD", "may not name"),
        ("DYLD_INSERT_LIBRARIES", "may not name"),
        ("1BAD", "not a valid environment variable name"),
        ("FIXTURE_MODE", "collides with launch.env"),
        ("FIXTURE_RESERVED", "collides with reserved_env"),
        ("FIXTURE_RUNTIME", "collides with requires.runtime_env"),
        ("FIXTURE_API_KEY", "collides with"),
        ("FIXTURE_BASE_URL", "collides with"),
    ] {
        let toml = with(&format!("[requires.macos-arm64]\nshell_env = [\"{bad}\"]"));
        let err = parse_recipe(&toml, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
        assert!(err.to_string().contains(why), "{bad}: {err}");
    }
    let both =
        with("[requires.macos-arm64]\ntemp_env = [\"FIXTURE_X\"]\nshell_env = [\"FIXTURE_X\"]");
    let err = parse_recipe(&both, user_src.clone()).unwrap_err();
    assert!(
        err.to_string().contains("collides with requires.temp_env"),
        "{err}"
    );

    let top = base.replace(
        "runtime_env = [\"FIXTURE_RUNTIME\"]",
        "runtime_env = [\"FIXTURE_RUNTIME\"]\nshell_env = [\"FIXTURE_SHELL\"]",
    );
    for bad in [
        top,
        with("[requires.linux-aarch64]\nshell_env = [\"FIXTURE_SHELL\"]"),
    ] {
        let err = parse_recipe(&bad, user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{err}");
        assert!(err.to_string().contains("macOS-only"), "{err}");
    }
}

#[test]
fn tar_omissions_are_exact_regular_files_and_change_the_object_id() {
    let source = RecipeSource::Embedded;
    let plain = minimal_valid_recipe_toml();
    let base = plain.replace(
        "min_os = \"13.0\"",
        "min_os = \"13.0\"\nomit_files = [\"native/other.dylib\"]",
    );
    let platform = "macos-arm64";
    let resolved = |text| {
        parse_recipe(text, source.clone())
            .unwrap()
            .resolve(platform, None)
            .unwrap()
    };
    let original = resolved(&base);
    let unchanged = resolved(plain);
    assert_ne!(original.object_id(), unchanged.object_id());
    assert_ne!(original.recipe_digest(), unchanged.recipe_digest());

    let artifact = original
        .artifacts
        .into_iter()
        .find(|art| !art.omit_files.is_empty())
        .unwrap();
    let dir = scratch_dir("tar-omit");
    let archive = dir.join("bundle.tar.gz");
    write_gzip(
        &archive,
        &build_tar_bytes(&[
            (b"native/other.dylib", b'0', 0o644, b"skip", b""),
            (b"native/other.dylib.txt", b'0', 0o644, b"keep", b""),
            (b"native/link", b'2', 0o777, b"", b"other.dylib.txt"),
        ]),
    );
    let out = dir.join("out");
    extract_artifact(&artifact, &archive, &out, ExtractLimits::default()).unwrap();
    assert!(!out.join("native/other.dylib").exists());
    assert_eq!(
        std::fs::read(out.join("native/other.dylib.txt")).unwrap(),
        b"keep"
    );

    for path in ["native/link", "native/missing"] {
        let artifact = ArtifactDecl {
            omit_files: vec![path.into()],
            ..artifact.clone()
        };
        let err = extract_artifact(
            &artifact,
            &archive,
            &dir.join(path),
            ExtractLimits::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("omit_files"), "{err}");
    }
    let invalid = plain.replace(
        "archive_format = \"tar.gz\"",
        "archive_format = \"tar.gz\"\nomit_files = [\"../outside\"]",
    );
    let err = parse_recipe(&invalid, source).unwrap_err();
    assert!(err.to_string().contains("omit_files"), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// `add-agent-adhoc-resign` 3.1: `macos_signature = "adhoc"` on a macOS
/// artifact parses and changes both ids; on a Linux artifact, or with
/// another value, it is refused at layer `config`. Without it the ids are
/// the golden vectors above.
#[test]
fn macos_signature_is_macos_only_adhoc_only_and_fed_to_ids_only_when_declared() {
    let base = minimal_valid_recipe_toml();
    let mac_line = "min_os = \"13.0\"\n";
    assert_eq!(base.matches(mac_line).count(), 1);
    let declared = base.replace(mac_line, "min_os = \"13.0\"\nmacos_signature = \"adhoc\"\n");
    let plain = parse_recipe(base, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    let signed = parse_recipe(&declared, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert_eq!(
        signed.artifacts[0].macos_signature,
        Some(super::recipe::MacosSignature::Adhoc)
    );
    assert_eq!(plain.artifacts[0].macos_signature, None);
    assert_eq!(
        plain.object_id(),
        "fdae908c93a0f6b8b83fbb5bd6b5e7187f4b3c2ac4c8852861ace37fc95241b5"
    );
    assert_ne!(signed.object_id(), plain.object_id());
    assert_ne!(signed.recipe_digest(), plain.recipe_digest());

    // Disclosed (D6): `agent list` names the platform, `up` prints one line.
    let loaded = parse_recipe(&declared, RecipeSource::Embedded).unwrap();
    assert_eq!(loaded.resigned_platforms(), vec!["macos-arm64"]);
    assert!(
        parse_recipe(base, RecipeSource::Embedded)
            .unwrap()
            .resigned_platforms()
            .is_empty()
    );
    let line = signed.resign_disclosure().unwrap();
    assert!(!line.contains('\n'), "{line}");
    for needle in [
        "re-signed ad-hoc",
        "macos-arm64",
        "vendor's signature",
        "hardened runtime",
        "redirect",
    ] {
        assert!(line.contains(needle), "{needle}: {line}");
    }
    assert_eq!(plain.resign_disclosure(), None);
    assert_eq!(
        loaded
            .resolve("linux-aarch64", None)
            .unwrap()
            .resign_disclosure(),
        None
    );

    // The record of a sandbox started before this field existed still reads,
    // and a resolved recipe without it serializes without it.
    let json = serde_json::to_string(&plain.artifacts[0]).unwrap();
    assert!(!json.contains("macos_signature"), "{json}");
    let round: ArtifactDecl = serde_json::from_str(&json).unwrap();
    assert_eq!(round, plain.artifacts[0]);

    let linux = base.replace(
        "libc = \"gnu\"\n",
        "libc = \"gnu\"\nmacos_signature = \"adhoc\"\n",
    );
    let other = base.replace(
        mac_line,
        "min_os = \"13.0\"\nmacos_signature = \"developer-id\"\n",
    );
    for (what, text) in [("linux", linux), ("value", other)] {
        let err = parse_recipe(&text, RecipeSource::Embedded).unwrap_err();
        assert_eq!(err.layer(), "config", "{what}: {err}");
        assert!(err.to_string().contains("macos_signature"), "{what}: {err}");
    }
}

/// `add-agent-recipe-matrix` D3: `endpoint_args` must name `{endpoint}`,
/// is fed to `recipe_digest` only when declared, and `agent run` replaces
/// `{endpoint}` with the URL `up` exported for the broker's `endpoint_env`.
#[test]
fn endpoint_args_are_validated_fed_only_when_declared_and_expanded() {
    let base = minimal_valid_recipe_toml();
    let anchor = "placeholder = \"sk-devcroft-{}\"\n";
    assert_eq!(base.matches(anchor).count(), 1);
    let with = |args: &str| base.replace(anchor, &format!("{anchor}endpoint_args = {args}\n"));
    let declared = with(r#"["-c", "openai_base_url={endpoint}/v1"]"#);
    for bad in [
        r#"[]"#,
        r#"["-c", "openai_base_url=x"]"#,
        r#"["{endpoint}", ""]"#,
    ] {
        let err = parse_recipe(&with(bad), RecipeSource::Embedded).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }
    let plain = parse_recipe(base, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    let args = parse_recipe(&declared, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert!(plain.auth.broker.as_ref().unwrap().endpoint_args.is_empty());
    assert_eq!(plain.object_id(), args.object_id(), "artifacts unchanged");
    assert_ne!(plain.recipe_digest(), args.recipe_digest());

    let broker = |env: &str| crate::config::BrokerDecl {
        host: "h.example".into(),
        header: "authorization".into(),
        env: format!("{env}_KEY"),
        endpoint_env: env.into(),
        placeholder: None,
    };
    let recorded = |resolved: super::recipe::ResolvedRecipe| crate::lifecycle::RecordedAgent {
        recipe: resolved.name.clone(),
        requested_version: None,
        resolved_version: resolved.version.clone(),
        auth_mode: "api-key".into(),
        source: RecipeSource::Embedded.display_label(),
        selection_provenance: "[agent]".into(),
        protocol_version: 1,
        object_id: resolved.object_id(),
        recipe_digest: resolved.recipe_digest(),
        resolved_recipe: resolved,
    };
    let brokers = [broker("OTHER_URL"), broker("FIXTURE_BASE_URL")];
    assert_eq!(
        super::run::broker_endpoint_args(&recorded(args.clone()), &brokers, Some(4242)).unwrap(),
        ["-c", "openai_base_url=http://127.0.0.1:4242/broker1/v1"]
    );
    assert!(
        super::run::broker_endpoint_args(&recorded(plain), &brokers, Some(4242))
            .unwrap()
            .is_empty()
    );
    let err =
        super::run::broker_endpoint_args(&recorded(args), &brokers[..1], Some(4242)).unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
    assert!(err.to_string().contains("FIXTURE_BASE_URL"), "{err}");
}

/// `add-agent-recipe-matrix`: `[launch] args` are literal, refused when
/// empty, NUL-bearing or carrying `{endpoint}`, change the digest only when
/// declared, and come before the endpoint and the user's arguments.
#[test]
fn launch_args_validate_change_the_digest_only_when_declared_and_lead_the_argv() {
    let base = minimal_valid_recipe_toml();
    let anchor = "[launch.env]\n";
    assert_eq!(base.matches(anchor).count(), 1);
    let with = |args: &str| base.replace(anchor, &format!("[launch]\nargs = {args}\n\n{anchor}"));
    for bad in [
        r#"["-c", ""]"#,
        "[\"a\\u0000b\"]",
        r#"["--url={endpoint}"]"#,
    ] {
        let err = parse_recipe(&with(bad), RecipeSource::Embedded).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
    }
    let resolve = |toml: &str| {
        parse_recipe(toml, RecipeSource::Embedded)
            .unwrap()
            .resolve("macos-arm64", None)
            .unwrap()
    };
    let plain = resolve(base);
    let declared = resolve(&with(
        r#"["-c", "sandbox_mode=\"danger-full-access\"", "-c", "a=false"]"#,
    ));
    assert!(plain.launch_args.is_empty());
    assert_eq!(
        declared.launch_args,
        ["-c", "sandbox_mode=\"danger-full-access\"", "-c", "a=false"]
    );
    assert_eq!(
        plain.object_id(),
        declared.object_id(),
        "artifacts unchanged"
    );
    assert_ne!(plain.recipe_digest(), declared.recipe_digest());
    assert_eq!(
        plain.recipe_digest(),
        resolve(&with("[]")).recipe_digest(),
        "empty is undeclared"
    );

    let recorded = crate::lifecycle::RecordedAgent {
        recipe: declared.name.clone(),
        requested_version: None,
        resolved_version: declared.version.clone(),
        auth_mode: "api-key".into(),
        source: RecipeSource::Embedded.display_label(),
        selection_provenance: "[agent]".into(),
        protocol_version: 1,
        object_id: declared.object_id(),
        recipe_digest: declared.recipe_digest(),
        resolved_recipe: declared,
    };
    assert_eq!(
        super::run::agent_run_extra_args(
            &recorded,
            vec!["-c".into(), "url=E".into()],
            vec!["-c".into(), "a=true".into(), "exec".into()],
        ),
        [
            "-c",
            "sandbox_mode=\"danger-full-access\"",
            "-c",
            "a=false",
            "-c",
            "url=E",
            "-c",
            "a=true",
            "exec"
        ]
    );
    // A `Meta` recorded before the field reads with no arguments.
    let mut json = serde_json::to_value(&recorded.resolved_recipe).unwrap();
    json.as_object_mut().unwrap().remove("launch_args");
    let old: super::recipe::ResolvedRecipe = serde_json::from_value(json).unwrap();
    assert!(old.launch_args.is_empty());
}

/// `add-claude-agent-recipe` 1.4: `[launch.home_json]` and the broker's
/// `approve_placeholder` are validated against the recipe's own
/// `state_paths`, and change the digest only when declared.
#[test]
fn home_json_and_approve_placeholder_validate_and_change_the_digest_only_when_declared() {
    let base = minimal_valid_recipe_toml();
    let user_src = RecipeSource::User("/tmp/home-json-recipe.toml".into());
    let with = |launch: &str, broker: &str| {
        base.replace(
            "[launch.env]\nFIXTURE_MODE = \"1\"",
            &format!("[launch.env]\nFIXTURE_MODE = \"1\"\n\n[launch.home_json]\n{launch}"),
        )
        .replace(
            "placeholder = \"sk-devcroft-{}\"",
            &format!("placeholder = \"sk-devcroft-{{}}\"\n{broker}"),
        )
    };
    let resolve = |toml: &str| {
        parse_recipe(toml, user_src.clone())
            .unwrap()
            .resolve("macos-arm64", None)
            .unwrap()
    };
    let approval = "approve_placeholder = \".config/fixture/state.json#/keys/approved\"\n\
                    approve_placeholder_chars = 20";
    let declared = with(
        "\".config/fixture/state.json#/onboarded\" = true\n\
         \".config/fixture/state.json#/ui/theme\" = \"dark\"",
        approval,
    );
    let r = resolve(&declared);
    assert_eq!(
        r.home_json[".config/fixture/state.json#/onboarded"],
        serde_json::json!(true)
    );
    let a = r
        .auth
        .broker
        .as_ref()
        .unwrap()
        .approve_placeholder
        .as_ref()
        .unwrap();
    assert_eq!(
        (a.json_key.as_str(), a.chars),
        (".config/fixture/state.json#/keys/approved", 20)
    );

    // In the digest only when declared, and never in the object id.
    let plain = resolve(base);
    let only_launch = resolve(&with(
        "\".config/fixture/state.json#/onboarded\" = true",
        "",
    ));
    let only_broker = resolve(&with("", approval));
    for r in [&only_launch, &only_broker] {
        assert_ne!(r.recipe_digest(), plain.recipe_digest());
        assert_eq!(r.object_id(), plain.object_id());
    }
    assert_eq!(
        resolve(&with("", "")).recipe_digest(),
        plain.recipe_digest()
    );
    assert_ne!(
        resolve(&with(
            "\".config/fixture/state.json#/onboarded\" = false",
            ""
        ))
        .recipe_digest(),
        only_launch.recipe_digest()
    );
    let recorded = serde_json::to_string(&plain).unwrap();
    assert!(!recorded.contains("home_json") && !recorded.contains("approve_placeholder"));

    for (launch, broker, why) in [
        (
            "\".bashrc#/x\" = true",
            "",
            "none of the recipe's state_paths",
        ),
        (
            "\".config/fixtureX/s.json#/x\" = true",
            "",
            "none of the recipe's state_paths",
        ),
        (
            "\".config/fixture/../x.json#/x\" = true",
            "",
            "invalid path",
        ),
        ("\".config/fixture/s.json\" = true", "", "format"),
        (
            "\".config/fixture/s.json#/a//b\" = true",
            "",
            "plain, non-empty",
        ),
        (
            "\".config/fixture/s.json#/a~1b\" = true",
            "",
            "plain, non-empty",
        ),
        (
            "\".config/fixture/s.json#/x\" = 1.5",
            "",
            "string, integer or boolean",
        ),
        (
            "\".config/fixture/s.json#/x\" = [1]",
            "",
            "string, integer or boolean",
        ),
        (
            "",
            "approve_placeholder = \".config/fixture/s.json#/k\"",
            "together",
        ),
        ("", "approve_placeholder_chars = 20", "together"),
        (
            "",
            "approve_placeholder = \".config/fixture/s.json#/k\"\napprove_placeholder_chars = 0",
            "between 1 and 64",
        ),
        (
            "",
            "approve_placeholder = \".config/fixture/s.json#/k\"\napprove_placeholder_chars = 65",
            "between 1 and 64",
        ),
        (
            "",
            "approve_placeholder = \".profile#/k\"\napprove_placeholder_chars = 20",
            "none of the recipe's state_paths",
        ),
    ] {
        let err = parse_recipe(&with(launch, broker), user_src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{launch} {broker}: {err}");
        assert!(err.to_string().contains(why), "{launch} {broker}: {err}");
    }
}

/// `add-claude-agent-recipe` 1.4: `up` writes absent settings, replaces the
/// approved placeholder, keeps every other key, and leaves a redirected or
/// malformed file alone with a message instead of failing.
#[test]
fn recipe_home_settings_fill_absent_keys_replace_the_approval_and_never_follow_links() {
    use super::home_config::apply_recipe_home_settings;
    let toml = minimal_valid_recipe_toml()
        .replace(
            "[launch.env]\nFIXTURE_MODE = \"1\"",
            "[launch.env]\nFIXTURE_MODE = \"1\"\n\n[launch.home_json]\n\
             \".config/fixture/state.json#/onboarded\" = true\n\
             \".config/fixture/state.json#/ui/theme\" = \"dark\"",
        )
        .replace(
            "placeholder = \"sk-devcroft-{}\"",
            "placeholder = \"sk-devcroft-{}\"\n\
             approve_placeholder = \".config/fixture/state.json#/keys/approved\"\n\
             approve_placeholder_chars = 6",
        );
    let recipe = parse_recipe(&toml, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    let artifact = scratch_dir("home-json");
    let dir = artifact.join("home/.config/fixture");
    let file = dir.join("state.json");
    let read =
        || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap() };

    // Absent file: created with every entry, owner-only.
    assert!(
        apply_recipe_home_settings(&artifact, &recipe, Some("sk-devcroft-0123abcdef"), None)
            .is_empty()
    );
    assert_eq!(
        read(),
        serde_json::json!({"onboarded": true, "ui": {"theme": "dark"}, "keys": {"approved": ["abcdef"]}})
    );
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // A value the agent wrote is kept, the approval holds only the new
    // placeholder, and unrelated keys survive.
    std::fs::write(
        &file,
        r#"{"onboarded": false, "ui": {"theme": "light", "font": 3}, "keys": {"approved": ["old111"], "rejected": ["x"]}, "login": "keep"}"#,
    )
    .unwrap();
    assert!(
        apply_recipe_home_settings(&artifact, &recipe, Some("sk-devcroft-99ffee"), None).is_empty()
    );
    assert_eq!(
        read(),
        serde_json::json!({"onboarded": false, "ui": {"theme": "light", "font": 3},
            "keys": {"approved": ["99ffee"], "rejected": ["x"]}, "login": "keep"})
    );
    // Without a placeholder (a mode with no broker), only absent keys.
    std::fs::write(&file, "{}").unwrap();
    assert!(apply_recipe_home_settings(&artifact, &recipe, None, None).is_empty());
    assert_eq!(
        read(),
        serde_json::json!({"onboarded": true, "ui": {"theme": "dark"}})
    );

    // Left unchanged, each with one message naming the file.
    for (contents, why) in [
        ("{not json", "malformed"),
        ("[1]", "JSON object"),
        (r#"{"ui": "flat"}"#, "not an object"),
    ] {
        std::fs::write(&file, contents).unwrap();
        let problems = apply_recipe_home_settings(&artifact, &recipe, Some("sk-devcroft-1"), None);
        assert_eq!(problems.len(), 1, "{contents}: {problems:?}");
        assert!(
            problems[0].contains(".config/fixture/state.json") && problems[0].contains(why),
            "{problems:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), contents);
    }

    // A link planted by the sandbox is never written through.
    let outside = artifact.join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&outside, &file).unwrap();
    let problems = apply_recipe_home_settings(&artifact, &recipe, Some("sk-devcroft-1"), None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
    assert!(
        std::fs::symlink_metadata(&file)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let _ = std::fs::remove_dir_all(&artifact);
}

/// `minimal_valid_recipe_toml` with an `endpoint_json` table after its broker.
fn with_endpoint_json(entries: &str) -> String {
    minimal_valid_recipe_toml().replace(
        "placeholder = \"sk-devcroft-{}\"\n",
        &format!(
            "placeholder = \"sk-devcroft-{{}}\"\n\n[auth.api-key.broker.endpoint_json]\n{entries}\n"
        ),
    )
}

/// `add-agent-recipe-matrix` D11: `endpoint_json` is validated, never
/// overlaps another key `up` writes, and changes the digest only when
/// declared.
#[test]
fn endpoint_json_validates_and_changes_the_digest_only_when_declared() {
    let src = RecipeSource::User("/tmp/endpoint-json-recipe.toml".into());
    let resolve = |toml: &str| {
        parse_recipe(toml, src.clone())
            .unwrap()
            .resolve("macos-arm64", None)
            .unwrap()
    };
    let key = "\".config/fixture/m.json#/p/a/baseUrl\"";
    let plain = resolve(minimal_valid_recipe_toml());
    let bare = resolve(&with_endpoint_json(&format!("{key} = \"{{endpoint}}\"")));
    let v1 = resolve(&with_endpoint_json(&format!("{key} = \"{{endpoint}}/v1\"")));
    assert_ne!(bare.recipe_digest(), plain.recipe_digest());
    assert_ne!(bare.recipe_digest(), v1.recipe_digest());
    assert_eq!(bare.object_id(), plain.object_id());
    assert_eq!(
        resolve(&with_endpoint_json("")).recipe_digest(),
        plain.recipe_digest()
    );
    // A `Meta` without the field still reads, and doesn't gain it.
    let recorded = serde_json::to_string(&plain).unwrap();
    assert!(!recorded.contains("endpoint_json"));
    let back: super::recipe::ResolvedRecipe = serde_json::from_str(&recorded).unwrap();
    assert_eq!(back, plain);

    let home_json = |entry: &str, toml: String| {
        toml.replace(
            "[launch.env]\nFIXTURE_MODE = \"1\"",
            &format!("[launch.env]\nFIXTURE_MODE = \"1\"\n\n[launch.home_json]\n{entry}"),
        )
    };
    let good = with_endpoint_json(&format!("{key} = \"{{endpoint}}\""));
    // Another key of the same object doesn't overlap.
    resolve(&home_json(
        "\".config/fixture/m.json#/p/a/baseUrl2\" = true",
        good.clone(),
    ));
    let approval = "approve_placeholder = \".config/fixture/m.json#/p\"\n\
                    approve_placeholder_chars = 20\n\n[auth.api-key.broker.endpoint_json]";
    for (toml, why) in [
        (
            with_endpoint_json("\".bashrc#/x\" = \"{endpoint}\""),
            "none of the recipe's state_paths",
        ),
        (
            with_endpoint_json("\".config/fixture/../m.json#/x\" = \"{endpoint}\""),
            "invalid path",
        ),
        (
            with_endpoint_json(&format!("{key} = \"http://127.0.0.1:1\"")),
            "launch.home_json",
        ),
        (
            with_endpoint_json(&format!("{key} = \"{{endpoint}}\\u0000\"")),
            "NUL",
        ),
        (
            home_json(&format!("{key} = \"x\""), good.clone()),
            "overlaps",
        ),
        (
            home_json("\".config/fixture/m.json#/p\" = \"x\"", good.clone()),
            "overlaps",
        ),
        (
            with_endpoint_json(&format!(
                "{key} = \"{{endpoint}}\"\n\".config/fixture/m.json#/p/a\" = \"{{endpoint}}\""
            )),
            "overlaps",
        ),
        (
            good.replace("[auth.api-key.broker.endpoint_json]", approval),
            "overlaps",
        ),
        (
            good.replace(
                "[[platforms.linux-aarch64.artifacts]]",
                "[auth.login]\nplatforms = [\"macos-arm64\"]\n\n\
                 [[platforms.linux-aarch64.artifacts]]",
            ),
            "one auth mode",
        ),
    ] {
        let err = parse_recipe(&toml, src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{err}");
        assert!(err.to_string().contains(why), "wanted {why:?}: {err}");
    }
}

/// `add-agent-recipe-matrix` D11, on the embedded pi recipe: each `up`
/// replaces the endpoint, keeps the user's other settings, and never writes
/// through a link.
#[test]
fn pi_gets_the_current_broker_endpoint_in_its_models_file() {
    use super::home_config::apply_recipe_home_settings;
    let recipe = load_embedded_recipes()
        .unwrap()
        .into_iter()
        .find(|r| r.name == "pi")
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    let artifact = scratch_dir("endpoint-json");
    let file = artifact.join("home/.pi/agent/models.json");
    let read =
        || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap() };
    let apply = |endpoint| apply_recipe_home_settings(&artifact, &recipe, Some("ph"), endpoint);

    let first = "http://127.0.0.1:40001/broker0";
    assert!(apply(Some(first)).is_empty());
    assert_eq!(
        read(),
        serde_json::json!({"providers": {"anthropic": {"baseUrl": first}}})
    );
    // The next `up` has another port; what the user added stays.
    std::fs::write(
        &file,
        r#"{"providers": {"anthropic": {"baseUrl": "http://127.0.0.1:40001/broker0", "x": 1}, "local": {"baseUrl": "http://127.0.0.1:1"}}}"#,
    )
    .unwrap();
    let second = "http://127.0.0.1:40002/broker0";
    assert!(apply(Some(second)).is_empty());
    let want = serde_json::json!({"providers": {
        "anthropic": {"baseUrl": second, "x": 1}, "local": {"baseUrl": "http://127.0.0.1:1"}}});
    assert_eq!(read(), want);
    // No endpoint, nothing to write.
    assert!(apply(None).is_empty());
    assert_eq!(read(), want);

    // A file that can't be updated is left alone, and the message says the
    // agent has no endpoint, not that it asks first-run questions.
    std::fs::write(&file, "{broken").unwrap();
    let outside = artifact.join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    for link in [false, true] {
        if link {
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&outside, &file).unwrap();
        }
        let problems = apply(Some(first));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains(".pi/agent/models.json")
                && problems[0].contains("without its broker endpoint"),
            "{problems:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
    let _ = std::fs::remove_dir_all(&artifact);
}

fn npm_integrity(seed: u8) -> String {
    use base64::Engine as _;
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode([seed; 64])
    )
}

/// One lockfile entry of the macOS `npm-lock` fixture artifact.
fn npm_pkg(path: &str, seed: u8, extra: &str) -> String {
    let name = path.rsplit_once("node_modules/").map_or(path, |(_, n)| n);
    let base = name.rsplit('/').next().unwrap();
    format!(
        "[[platforms.macos-arm64.artifacts.packages]]\npath = \"{path}\"\n\
         resolved = \"https://registry.example.invalid/{name}/-/{base}-1.0.0.tgz\"\n\
         integrity = \"{}\"\n{extra}\n",
        npm_integrity(seed)
    )
}

/// The minimal recipe plus a second macOS artifact of layout `npm-lock`.
fn npm_recipe(artifact_fields: &str, packages: &str) -> String {
    format!(
        "{}\n[[platforms.macos-arm64.artifacts]]\nurl = \"https://registry.example.invalid/\"\n\
         layout = \"npm-lock\"\ndest = \"adapter\"\narch = \"aarch64\"\nmin_os = \"13.0\"\n\
         {artifact_fields}\n{packages}",
        minimal_valid_recipe_toml()
    )
}

#[test]
fn npm_lock_keeps_this_platforms_packages_and_digests_them() {
    let packages = [
        npm_pkg(
            "node_modules/@scope/adapter",
            1,
            "bin = { adapter = \"./dist/index.js\" }",
        ),
        npm_pkg(
            "node_modules/@scope/adapter/node_modules/zod",
            2,
            "bin = { zod-cli = \"cli.js\" }",
        ),
        npm_pkg(
            "node_modules/@scope/native-darwin-arm64",
            3,
            "optional = true\nos = [\"darwin\"]\ncpu = [\"arm64\"]",
        ),
        npm_pkg(
            "node_modules/@scope/native-darwin-x64",
            4,
            "optional = true\nos = [\"darwin\"]\ncpu = [\"x64\"]",
        ),
        npm_pkg(
            "node_modules/@scope/native-linux-arm64",
            5,
            "optional = true\nos = [\"linux\"]\ncpu = [\"arm64\"]\nlibc = [\"glibc\"]",
        ),
        npm_pkg(
            "node_modules/not-windows",
            6,
            "os = [\"!win32\"]\nhasInstallScript = true",
        ),
    ]
    .concat();
    let txt = npm_recipe(
        "omit_install_scripts = [\"node_modules/not-windows\"]",
        &packages,
    );
    let loaded = parse_recipe(&txt, RecipeSource::Embedded).unwrap();
    let resolved = loaded.resolve("macos-arm64", None).unwrap();
    let art = resolved
        .artifacts
        .iter()
        .find(|a| a.layout == Layout::NpmLock)
        .expect("npm-lock artifact");
    let npm = art.npm.as_ref().unwrap();
    let paths: Vec<&str> = npm.packages.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "node_modules/@scope/adapter",
            "node_modules/@scope/adapter/node_modules/zod",
            "node_modules/@scope/native-darwin-arm64",
            "node_modules/not-windows",
        ]
    );
    // `./` is dropped from a bin path; a nested package's bins aren't linked.
    assert_eq!(
        npm.packages[0].bin.get("adapter").map(String::as_str),
        Some("dist/index.js")
    );
    assert!(npm.packages[1].bin.is_empty());
    assert_eq!(npm.packages[0].name(), "@scope/adapter");
    assert!(npm.packages[3].install_script_omitted);
    assert_eq!(npm.packages[0].sha512(), Some([1u8; 64]));
    // The artifact's digest is computed from the list, and the object id
    // follows any package's integrity.
    assert_eq!(art.sha256, npm.digest());
    let changed = txt.replacen(&npm_integrity(2), &npm_integrity(9), 1);
    let changed = parse_recipe(&changed, RecipeSource::Embedded)
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert_ne!(changed.object_id(), resolved.object_id());
}

#[test]
fn npm_lock_refuses_what_it_cannot_install_unchanged() {
    let user_src = RecipeSource::User("/tmp/npm-recipe.toml".into());
    let ok = npm_pkg("node_modules/a", 1, "");
    let cases: Vec<(String, &str)> = vec![
        (
            npm_recipe(
                "sha256 = \"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"",
                &ok,
            ),
            "sha256",
        ),
        (
            npm_recipe("", &ok).replace(
                "url = \"https://registry.example.invalid/\"",
                "url = \"https://registry.example.invalid\"",
            ),
            "must end with `/`",
        ),
        (npm_recipe("", ""), "no `packages`"),
        (
            npm_recipe("", &ok).replace(
                "https://registry.example.invalid/a/-/",
                "https://elsewhere.example.invalid/a/-/",
            ),
            "under the registry",
        ),
        (
            npm_recipe("", &ok).replace(
                "https://registry.example.invalid/a/-/",
                "https://registry.example.invalid/a/../../",
            ),
            "under the registry",
        ),
        (
            npm_recipe("", &npm_pkg("node_modules/a", 1, "hasInstallScript = true")),
            "install script",
        ),
        (
            npm_recipe("omit_install_scripts = [\"node_modules/b\"]", &ok),
            "omit_install_scripts",
        ),
        (
            npm_recipe("", &npm_pkg("node_modules/a", 1, "link = true")),
            "link",
        ),
        (
            npm_recipe("", &ok).replace(&npm_integrity(1), "sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA="),
            "sha512",
        ),
        (npm_recipe("", &[ok.clone(), ok.clone()].concat()), "twice"),
        (
            npm_recipe("", &npm_pkg("node_modules/a", 1, "os = [\"linux\"]")),
            "excludes this platform",
        ),
        (npm_recipe("", &npm_pkg("node_modules/../a", 1, "")), "path"),
        (npm_recipe("", &npm_pkg("lib/a", 1, "")), "path"),
        (
            npm_recipe("", &npm_pkg("node_modules/a", 1, "bin = { a = \"../x\" }")),
            "bin",
        ),
        (
            npm_recipe(
                "",
                &[
                    npm_pkg("node_modules/a", 1, "bin = { tool = \"a.js\" }"),
                    npm_pkg("node_modules/b", 2, "bin = { tool = \"b.js\" }"),
                ]
                .concat(),
            ),
            "another top-level package",
        ),
        (
            npm_recipe("", &npm_pkg("node_modules/a", 1, "unknownField = 1")),
            "unknownField",
        ),
    ];
    for (txt, needle) in cases {
        let err = parse_recipe(&txt, user_src.clone())
            .and_then(|l| l.resolve("macos-arm64", None))
            .unwrap_err();
        assert_eq!(err.layer(), "config", "{needle}: {err}");
        assert!(err.to_string().contains(needle), "{needle}: {err}");
    }

    // `packages` belong to an npm-lock artifact only.
    let stray = format!("{}{}", minimal_valid_recipe_toml(), ok);
    let err = parse_recipe(&stray, user_src).unwrap_err();
    assert!(err.to_string().contains("npm-lock"), "{err}");
}

/// A gzip tarball of `(path, mode, contents)` regular files and
/// `(path, target)` symlinks.
fn npm_tgz(path: &Path, files: &[(&str, u32, &[u8])], links: &[(&str, &str)]) {
    let mut entries: Vec<TarEntry<'_>> = files
        .iter()
        .map(|(n, m, b)| (n.as_bytes(), b'0', *m, *b, &b""[..]))
        .collect();
    entries.extend(
        links
            .iter()
            .map(|(n, t)| (n.as_bytes(), b'2', 0o777, &b""[..], t.as_bytes())),
    );
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&build_tar_bytes(&entries)).unwrap();
    std::fs::write(path, enc.finish().unwrap()).unwrap();
}

#[test]
fn npm_package_unpacks_below_its_path_without_the_tarball_top_directory() {
    use super::extract::extract_npm_package;
    let dir = scratch_dir("npm-extract");
    let tgz = dir.join("a.tgz");
    npm_tgz(
        &tgz,
        &[
            ("package/package.json", 0o644, b"{}"),
            ("package/dist/index.js", 0o644, b"console.log(1)"),
        ],
        &[("package/dist/alias.js", "index.js")],
    );
    let content = dir.join("content");
    extract_npm_package(
        &tgz,
        &content,
        "adapter/node_modules/@scope/a",
        ExtractLimits::default(),
    )
    .unwrap();
    let pkg = content.join("adapter/node_modules/@scope/a");
    assert_eq!(std::fs::read(pkg.join("package.json")).unwrap(), b"{}");
    assert!(pkg.join("dist/index.js").is_file());
    assert!(
        pkg.join("dist/alias.js")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!pkg.join("package").exists());

    // A file beside the top directory is refused, not dropped.
    let stray = dir.join("stray.tgz");
    npm_tgz(
        &stray,
        &[("package/index.js", 0o644, b""), ("stray.txt", 0o644, b"x")],
        &[],
    );
    let err = extract_npm_package(
        &stray,
        &content,
        "adapter/node_modules/s",
        ExtractLimits::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("stray.txt"), "{err}");

    // A link out of the package's directory is refused, even into the object.
    let escape = dir.join("escape.tgz");
    npm_tgz(
        &escape,
        &[("package/index.js", 0o644, b"")],
        &[("package/peer.js", "../b/index.js")],
    );
    let err = extract_npm_package(
        &escape,
        &content,
        "adapter/node_modules/c",
        ExtractLimits::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("outside"), "{err}");

    // The package directory is a lockfile path, never an escape.
    let err = extract_npm_package(&tgz, &content, "../out", ExtractLimits::default()).unwrap_err();
    assert!(!dir.join("out").exists(), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A refused `node-tarball`: label, files, links, and what the error names.
type NodeRefusal<'a> = (
    &'a str,
    Vec<(&'a str, u32, &'a [u8])>,
    Vec<(&'a str, &'a str)>,
    &'a str,
);

#[test]
fn node_tarball_installs_only_the_runtime() {
    let dir = scratch_dir("node-tarball");
    let art = |dest: &str| ArtifactDecl {
        url: "https://nodejs.example.invalid/node-v1.tar.gz".into(),
        sha256: format!("sha256:{}", "0".repeat(64)),
        layout: Layout::NodeTarball,
        dest: Some(dest.into()),
        arch: CpuArch::Aarch64,
        min_os: OsVersion::parse("13.5").unwrap(),
        libc: None,
        macos_signature: None,
        npm: None,
        omit_files: Vec::new(),
    };
    // A left-out file that isn't a multiple of 512 bytes comes first: the
    // entries after it still line up.
    let tgz = dir.join("node.tgz");
    npm_tgz(
        &tgz,
        &[
            ("node-v1/README.md", 0o644, &[b'r'; 700]),
            ("node-v1/bin/node", 0o755, b"node-bytes"),
            ("node-v1/lib/node_modules/npm/bin/npm-cli.js", 0o755, b"npm"),
            ("node-v1/LICENSE", 0o644, b"license"),
        ],
        &[("node-v1/bin/npm", "../lib/node_modules/npm/bin/npm-cli.js")],
    );
    let out = dir.join("out");
    extract_artifact(&art("node"), &tgz, &out, ExtractLimits::default()).unwrap();
    assert_eq!(
        std::fs::read(out.join("node/bin/node")).unwrap(),
        b"node-bytes"
    );
    assert_eq!(std::fs::read(out.join("node/LICENSE")).unwrap(), b"license");
    let names = |p: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    };
    assert_eq!(names(&out.join("node")), ["LICENSE", "bin"]);
    assert_eq!(names(&out.join("node/bin")), ["node"]);

    // A runtime that is missing, or is a link, is refused; so is an unsafe
    // path among the entries that would be left out, and expansion limits
    // count those too.
    let cases: [NodeRefusal<'_>; 3] = [
        (
            "missing",
            vec![("n/LICENSE", 0o644, b"l")],
            vec![],
            "bin/node",
        ),
        (
            "link",
            vec![("n/LICENSE", 0o644, b"l"), ("n/bin/real", 0o755, b"x")],
            vec![("n/bin/node", "../LICENSE")],
            "bin/node",
        ),
        (
            "escape",
            vec![("n/../../evil", 0o644, b"x"), ("n/bin/node", 0o755, b"x")],
            vec![],
            "..",
        ),
    ];
    for (label, files, links, needle) in cases {
        let tgz = dir.join(format!("{label}.tgz"));
        npm_tgz(&tgz, &files, &links);
        let err = extract_artifact(
            &art("node"),
            &tgz,
            &dir.join(format!("out-{label}")),
            ExtractLimits::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains(needle), "{label}: {err}");
    }
    let small = ExtractLimits {
        max_expanded_bytes: 600,
        ..ExtractLimits::default()
    };
    let err = extract_artifact(&art("node"), &tgz, &dir.join("out-small"), small).unwrap_err();
    assert!(err.to_string().contains("max_expanded_bytes"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn node_tarball_and_object_arguments_are_validated_at_parse() {
    let src = RecipeSource::User("/tmp/node-recipe.toml".into());
    let node = |fields: &str| {
        format!(
            "{}\n[[platforms.macos-arm64.artifacts]]\nurl = \"https://nodejs.example.invalid/n.tar.gz\"\n\
             sha256 = \"sha256:{}\"\nlayout = \"node-tarball\"\narch = \"aarch64\"\nmin_os = \"13.5\"\n{fields}\n",
            minimal_valid_recipe_toml(),
            "0".repeat(64)
        )
    };
    parse_recipe(&node("dest = \"node\""), src.clone()).unwrap();
    for (fields, needle) in [
        ("", "must set `dest`"),
        (
            "dest = \"node\"\narchive_format = \"tar.gz\"",
            "archive_format",
        ),
    ] {
        let err = parse_recipe(&node(fields), src.clone()).unwrap_err();
        assert!(err.to_string().contains(needle), "{needle}: {err}");
    }

    let acp = |argv: &str| {
        minimal_valid_recipe_toml().replace(
            "acp = [\"bin/fixture\", \"--acp\"]",
            &format!("acp = {argv}"),
        )
    };
    parse_recipe(
        &acp("[\"bin/fixture\", \"{object}/lib/a.js\"]"),
        src.clone(),
    )
    .unwrap();
    for bad in [
        "[\"{object}/bin/fixture\"]",
        "[\"bin/fixture\", \"{object}\"]",
        "[\"bin/fixture\", \"{object}/../a.js\"]",
        "[\"bin/fixture\", \"--x={object}/a.js\"]",
    ] {
        let err = parse_recipe(&acp(bad), src.clone()).unwrap_err();
        assert_eq!(err.layer(), "config", "{bad}: {err}");
        assert!(err.to_string().contains("{object}"), "{bad}: {err}");
    }
}
