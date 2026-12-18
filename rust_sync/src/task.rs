//! Windows Task Scheduler entry: runs the sync every N hours, also when nobody is logged in.
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

const NAME: &str = "Ceebuild Tally Sync";

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let o = Command::new(cmd).args(args).output().with_context(|| format!("cannot run {cmd}"))?;
    if !o.status.success() {
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
        bail!("{cmd} failed: {} {}\nOpen Command Prompt with 'Run as administrator' and try again.", text(&o.stdout), text(&o.stderr));
    }
    Ok(())
}

fn xml(exe: &str, config: &str, dir: &str, hours: u32) -> String {
    let e = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    // S-1-5-19 = LOCAL SERVICE: needs no login and no stored password, and has few rights on the PC
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>Copies new and edited Tally data to the Neon database.</Description></RegistrationInfo>
<Triggers><TimeTrigger><Repetition><Interval>PT{hours}H</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><StartBoundary>2026-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger></Triggers>
<Principals><Principal id="Author"><UserId>S-1-5-19</UserId><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><Enabled>true</Enabled><ExecutionTimeLimit>PT1H45M</ExecutionTimeLimit></Settings>
<Actions Context="Author"><Exec><Command>{}</Command><Arguments>sync --config "{}"</Arguments><WorkingDirectory>{}</WorkingDirectory></Exec></Actions>
</Task>"#,
        e(exe), e(config), e(dir)
    )
}

pub fn install(config: &Path, hours: u32) -> Result<()> {
    if !(1..=24).contains(&hours) {
        bail!("hours must be 1 to 24");
    }
    let exe = std::env::current_exe()?.display().to_string();
    let config = std::path::absolute(config)?;
    let dir = config.parent().context("config has no folder")?.display().to_string();
    let file = std::env::temp_dir().join("ceebuild_task.xml");
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(xml(&exe, &config.display().to_string(), &dir, hours).encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(&file, bytes)?;
    let r = run("schtasks", &["/Create", "/F", "/TN", NAME, "/XML", &file.display().to_string()]);
    let _ = std::fs::remove_file(&file);
    r?;
    // the task account must be able to write the log, the lock and tally_drop\done
    run("icacls", &[&dir, "/grant", "*S-1-5-19:(OI)(CI)M"])?;
    println!("Installed: '{NAME}' runs every {hours} hour(s), also after a restart and without a login.");
    println!("Start it once now:  schtasks /Run /TN \"{NAME}\"");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    run("schtasks", &["/Delete", "/F", "/TN", NAME])?;
    println!("Removed: '{NAME}'. Data in the database was not touched.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_xml_is_valid() {
        let x = super::xml(r"C:\a & b\s.exe", r"C:\a & b\config.json", r"C:\a & b", 2);
        let d = roxmltree::Document::parse(&x).unwrap();
        let get = |t: &str| d.descendants().find(|n| n.tag_name().name() == t).unwrap().text().unwrap().to_string();
        assert_eq!(get("Interval"), "PT2H");
        assert_eq!(get("Command"), r"C:\a & b\s.exe");
    }
}
