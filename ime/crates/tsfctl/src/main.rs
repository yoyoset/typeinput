//! TSF 输入法登记工具:把文本服务 DLL 注册/注销到系统,不需要 regsvr32。
//!
//! 用法:
//!   tsfctl install   <dll 路径> [--machine]   登记 COM 类 + TSF 输入法条目
//!   tsfctl uninstall [--machine]               完全撤销 install 做的事
//!   tsfctl status                              列出本工具认识的条目是否存在
//!
//! 默认目标是正式的 TypeInput;P0 探针要显式写 `--tip=probe`(以前默认是探针,
//! `uninstall` 忘了带参数就会卸错东西)。`--machine` 写 HKLM(需管理员)。
//! 默认写 HKCU(不需要管理员);TSF 自己的输入法条目是否只写 HKCU,以实测为准,见 status 输出。

use windows::core::*;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::TextServices::*;
use windows_registry::{Key, CURRENT_USER, LOCAL_MACHINE};

/// 两个文本服务:P0 探针(默认,保持旧脚本行为)和 P1 正式的 TypeInput(`--tip=main`)。
/// GUID 必须与各自 crate 里的常量一致(probe_tip::CLSID_PROBE / tip::CLSID_TIP / PROFILE_TIP)。
const PROBE: (GUID, GUID, &str) = (
    GUID::from_u128(0x7b1f4c2a_5d3e_4a8b_9c61_2e0f8a3d5b17),
    GUID::from_u128(0xa4c8e1d0_3b72_4f59_8e26_91d7c05b6a38),
    "TypeInput 探针",
);
const MAIN: (GUID, GUID, &str) = (
    GUID::from_u128(0x5e2a9c41_7d38_4f0b_a6c5_1b84d93e07f2),
    GUID::from_u128(0xc93f1a6e_2b57_4d84_9e10_f3a7b5d82c46),
    "TypeInput",
);
const LANG_ZH_CN: u16 = 0x0804;

fn tip() -> (GUID, GUID, &'static str) {
    // 默认正式输入法。P0 探针是历史工具,要用就显式 `--tip=probe`——
    // 以前默认探针,导致 `uninstall` 忘带参数会卸错东西。
    if std::env::args().any(|a| a == "--tip=probe") {
        PROBE
    } else {
        MAIN
    }
}

fn clsid_str() -> String {
    format!("{{{:?}}}", tip().0).to_uppercase()
}

fn root(machine: bool) -> &'static Key {
    if machine { LOCAL_MACHINE } else { CURRENT_USER }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn categories() -> [GUID; 5] {
    [
        GUID_TFCAT_TIP_KEYBOARD,
        GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
        GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
        GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
        GUID_TFCAT_TIPCAP_COMLESS,
    ]
}

fn install(dll: &str, machine: bool) -> Result<()> {
    let path = std::fs::canonicalize(dll)
        .map_err(|e| Error::new(E_FAIL, format!("找不到 DLL {dll}: {e}")))?;
    let path = path.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let key = format!(r"Software\Classes\CLSID\{}", clsid_str());
    let k = root(machine).create(&key)?;
    k.set_string("", tip().2)?;
    let ik = root(machine).create(format!(r"{key}\InprocServer32"))?;
    ik.set_string("", &path)?;
    ik.set_string("ThreadingModel", "Apartment")?;
    println!("COM 类已写入 {}\\{key} → {path}", if machine { "HKLM" } else { "HKCU" });

    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let pm: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let r = pm.RegisterProfile(
            &tip().0,
            LANG_ZH_CN,
            &tip().1,
            &wide(tip().2),
            &[],
            0,
            HKL(std::ptr::null_mut()),
            0,
            true,
            0,
        );
        println!("RegisterProfile: {:?}", r);
        r?;
        let cm: ITfCategoryMgr = CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)?;
        for c in categories() {
            let r = cm.RegisterCategory(&tip().0, &c, &tip().0);
            println!("RegisterCategory {:?}: {:?}", c, r);
            r?;
        }
    }
    println!("完成。到 设置 → 时间和语言 → 语言和区域 → 中文(简体)→ 键盘 里应能看到 “{}”,Win+空格 切换。", tip().2);
    Ok(())
}

fn uninstall(machine: bool) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        if let Ok(cm) = CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) {
            for c in categories() {
                println!("UnregisterCategory {:?}: {:?}", c, cm.UnregisterCategory(&tip().0, &c, &tip().0));
            }
        }
        if let Ok(pm) =
            CoCreateInstance::<_, ITfInputProcessorProfileMgr>(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
        {
            println!("UnregisterProfile: {:?}", pm.UnregisterProfile(&tip().0, LANG_ZH_CN, &tip().1, 0));
        }
        if let Ok(pr) =
            CoCreateInstance::<_, ITfInputProcessorProfiles>(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
        {
            println!("Unregister: {:?}", pr.Unregister(&tip().0));
        }
    }
    let key = format!(r"Software\Classes\CLSID\{}", clsid_str());
    println!("删除 COM 类键: {:?}", root(machine).remove_tree(&key));
    Ok(())
}

fn status() {
    let key = format!(r"Software\Classes\CLSID\{}\InprocServer32", clsid_str());
    for (n, m) in [("HKCU", false), ("HKLM", true)] {
        match root(m).open(&key).and_then(|k| k.get_string("")) {
            Ok(p) => println!("{n} COM 类 → {p}"),
            Err(_) => println!("{n} COM 类 未登记"),
        }
    }
    let tip = format!(r"SOFTWARE\Microsoft\CTF\TIP\{}", clsid_str());
    for (n, m) in [("HKCU", false), ("HKLM", true)] {
        println!("{n}\\{tip}: {}",if root(m).open(&tip).is_ok() { "存在" } else { "不存在" });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let machine = args.iter().any(|a| a == "--machine");
    let rest: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let res = match rest.first().map(|s| s.as_str()) {
        Some("install") => match rest.get(1) {
            Some(dll) => install(dll, machine),
            None => {
                eprintln!("用法: tsfctl install <dll 路径> [--machine]");
                std::process::exit(2)
            }
        },
        Some("uninstall") => uninstall(machine),
        Some("status") => {
            status();
            Ok(())
        }
        _ => {
            eprintln!("用法: tsfctl install <dll> [--machine] | uninstall [--machine] | status");
            std::process::exit(2)
        }
    };
    if let Err(e) = res {
        eprintln!("失败: {e}");
        std::process::exit(1);
    }
}
