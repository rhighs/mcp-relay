use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::service::command;

const TASK: &str = "mcp-relay";

pub(crate) fn detach_console() {
    unsafe {
        windows_sys::Win32::System::Console::FreeConsole();
    }
}

pub(crate) fn programs() -> Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("Programs").join("mcp-relay"))
        .context("LOCALAPPDATA is not set")
}

pub(crate) fn quote(val: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in val.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        if c == '"' {
            out.push_str(&"\\".repeat(slashes * 2 + 1));
        } else {
            out.push_str(&"\\".repeat(slashes));
        }
        out.push(c);
        slashes = 0;
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

pub(crate) fn definition(args: &[String]) -> Result<Vec<u8>> {
    let (exe, rest) = args.split_first().context("service command missing")?;
    let user = match std::env::var("USERDOMAIN") {
        Ok(domain) => format!("{domain}\\{}", std::env::var("USERNAME")?),
        Err(_) => std::env::var("USERNAME")?,
    };
    let user = crate::service::xml(&user);
    let exe = crate::service::xml(exe);
    let args = crate::service::xml(
        &rest
            .iter()
            .map(|arg| quote(arg))
            .chain([String::from("--background")])
            .collect::<Vec<_>>()
            .join(" "),
    );
    let text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><StartWhenAvailable>true</StartWhenAvailable><RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure><IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd></IdleSettings><Hidden>true</Hidden></Settings><Actions Context=\"Author\"><Exec><Command>{exe}</Command><Arguments>{args}</Arguments></Exec></Actions></Task>\r\n"
    );
    Ok([0xFEFF_u16]
        .into_iter()
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect())
}

pub(crate) async fn install(path: &Path, listen: SocketAddr) -> Result<()> {
    stop(listen).await;
    command(
        "schtasks",
        &[
            "/Create",
            "/XML",
            path.to_str().context("invalid service path")?,
            "/TN",
            TASK,
            "/F",
        ],
    )
    .await?;
    command("schtasks", &["/Run", "/TN", TASK]).await
}

pub(crate) async fn restart(listen: SocketAddr) -> Result<()> {
    stop(listen).await;
    command("schtasks", &["/Run", "/TN", TASK]).await
}

pub(crate) async fn uninstall() {
    let _ = command("schtasks", &["/End", "/TN", TASK]).await;
    let _ = command("schtasks", &["/Delete", "/TN", TASK, "/F"]).await;
}

async fn stop(listen: SocketAddr) {
    let _ = command("schtasks", &["/End", "/TN", TASK]).await;
    let deadline = tokio::time::Instant::now() + crate::server::SHUTDOWN_DRAIN;
    while std::net::TcpListener::bind(listen).is_err() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_survive_command_line_to_argv() {
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote("C:\\x\\"), "\"C:\\x\\\\\"");
        assert_eq!(quote("\""), "\"\\\"\"");
        assert_eq!(quote("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn task_definition_is_utf16_and_runs_with_the_interactive_token() {
        let bytes = definition(&[
            "C:\\my tool\\mcp-relay.exe".into(),
            "--home".into(),
            "C:\\a & b".into(),
            "serve".into(),
        ])
        .unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16(&units).unwrap();
        assert!(text.contains("encoding=\"UTF-16\""));
        assert!(text.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(text.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(text.contains("<Command>C:\\my tool\\mcp-relay.exe</Command>"));
        assert!(text.contains("&quot;C:\\a &amp; b&quot;"));
        assert!(text.contains("&quot;serve&quot; --background</Arguments>"));
    }
}
