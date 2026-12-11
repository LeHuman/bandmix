pub fn register_app_identity() -> windows::core::Result<()> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, SHStrDupW, ShellLink as CLSID_ShellLink};

    let appdata = std::env::var_os("APPDATA").ok_or_else(|| {
        windows::core::Error::new(
            windows::core::HRESULT(0x80004005u32 as i32),
            "APPDATA is not set",
        )
    })?;
    let shortcut_directory = std::path::PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs");
    std::fs::create_dir_all(&shortcut_directory).map_err(|error| {
        windows::core::Error::new(
            windows::core::HRESULT(0x80004005u32 as i32),
            format!("failed to create Start Menu directory: {error}"),
        )
    })?;
    let shortcut_path = shortcut_directory.join("Bandmix.lnk");
    let exe_path = std::env::current_exe().map_err(|error| {
        windows::core::Error::new(
            windows::core::HRESULT(0x80004005u32 as i32),
            format!("failed to locate current executable: {error}"),
        )
    })?;
    let exe_path_string = exe_path.to_string_lossy().to_string();
    let working_directory = exe_path
        .parent()
        .ok_or_else(|| {
            windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "current executable has no parent directory",
            )
        })?
        .to_string_lossy()
        .to_string();
    let shortcut_path_string = shortcut_path.to_string_lossy().to_string();

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() {
            return Err(windows::core::Error::from(hr));
        }

        let shell_link: IShellLinkW = CoCreateInstance(&CLSID_ShellLink, None, CLSCTX_ALL)?;
        shell_link.SetPath(&HSTRING::from(exe_path_string.as_str()))?;
        shell_link.SetWorkingDirectory(&HSTRING::from(working_directory.as_str()))?;
        shell_link.SetIconLocation(&HSTRING::from(exe_path_string.as_str()), 1)?;

        let prop_store: IPropertyStore = shell_link.cast()?;
        let aumid = HSTRING::from("Bandmix.Player");
        let allocated = SHStrDupW(&aumid)?;
        let mut property = PROPVARIANT::default();
        (*property.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*property.Anonymous.Anonymous).Anonymous.pwszVal = allocated;

        prop_store.SetValue(&PKEY_AppUserModel_ID, &property)?;
        prop_store.Commit()?;
        PropVariantClear(&mut property)?;

        let persist_file: IPersistFile = shell_link.cast()?;
        persist_file.Save(&HSTRING::from(shortcut_path_string.as_str()), true)?;
        Ok(())
    }
}

pub fn set_app_id() -> windows::core::Result<()> {
    use windows::core::w;
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

    unsafe {
        SetCurrentProcessExplicitAppUserModelID(w!("Bandmix.Player"))?;
    }
    Ok(())
}
