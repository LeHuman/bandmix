fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=resource/bandmix.ico");

    // Build scripts are compiled for the host, so `cfg!(target_os)` would describe
    // the build machine. Check the target, so a Windows binary cross-compiled from
    // Linux still embeds its icon, which the media-controls window needs.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        use chrono::Datelike;
        use std::env;
        use std::fs;
        use std::path::PathBuf;

        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let rc_path = out_dir.join("embed_icon.rc");

        let escape_rc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");

        // 1. Read package metadata from Cargo-provided build script variables
        let name = env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "bandmix".to_string());
        let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
        let authors_raw = env::var("CARGO_PKG_AUTHORS").unwrap_or_default();
        let author = authors_raw
            .split(':')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown")
            .to_string();

        // 2. Determine version suffix
        let is_ci = env::var("GITHUB_ACTIONS").is_ok();
        let final_version = if is_ci {
            version.clone()
        } else {
            format!("{version}-dev")
        };

        // 3. Prepare version for .rc (comma separated numeric, 4 fields)
        let clean_version = version.split(['-', '+']).next().unwrap_or(&version);
        let mut version_parts: Vec<u16> = clean_version
            .split('.')
            .take(4)
            .map(|part| part.parse::<u16>().unwrap_or(0))
            .collect();
        while version_parts.len() < 4 {
            version_parts.push(0);
        }
        let file_version = version_parts
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let product_version = file_version.clone();

        // 4. Generate .rc content
        let icon_src = manifest_dir.join("resource/bandmix.ico");
        let icon_dst = out_dir.join("bandmix.ico");
        fs::copy(&icon_src, &icon_dst).expect("Failed to copy icon to OUT_DIR");

        let icon_abs_path = escape_rc(&icon_dst.to_string_lossy().replace('\\', "/"));
        let original_filename = escape_rc(&format!("{name}.exe"));
        let legal_copyright = escape_rc(&format!(
            "Copyright (C) {} {}",
            chrono::Utc::now().year(),
            author
        ));
        let author = escape_rc(&author);
        let name = escape_rc(&name);
        let final_version = escape_rc(&final_version);

        let rc_content = format!(
            r#"
1 ICON "{}"

1 VERSIONINFO
 FILEVERSION {file_version}
 PRODUCTVERSION {product_version}
 FILEFLAGSMASK 0x0000003fL
 FILEFLAGS 0x00000000L
 FILEOS 0x00040004L
 FILETYPE 0x00000001L
 FILESUBTYPE 0x00000000L
BEGIN
   BLOCK "StringFileInfo"
   BEGIN
      BLOCK "040904B0"
      BEGIN
         VALUE "CompanyName", "{author}"
         VALUE "FileDescription", "{name}"
         VALUE "FileVersion", "{final_version}"
         VALUE "InternalName", "{name}"
         VALUE "LegalCopyright", "{legal_copyright}"
         VALUE "OriginalFilename", "{original_filename}"
         VALUE "ProductName", "{name}"
         VALUE "ProductVersion", "{final_version}"
      END
   END
   BLOCK "VarFileInfo"
   BEGIN
      VALUE "Translation", 0x0409, 1200
   END
END
"#,
            icon_abs_path,
            file_version = file_version,
            product_version = product_version,
            author = author,
            name = name,
            final_version = final_version,
            legal_copyright = legal_copyright,
            original_filename = original_filename,
        );

        fs::write(&rc_path, rc_content).expect("Failed to write .rc file");

        // 5. Compile the generated .rc file. A missing resource compiler must fail
        // the build: without this resource the media-controls window cannot start.
        embed_resource::compile(&rc_path, embed_resource::NONE)
            .manifest_required()
            .expect("failed to compile the Windows resource file");
    }
}
