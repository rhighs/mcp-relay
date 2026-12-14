use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::service::{command, xml};

const TASK: &str = "mcp-relay";

const UTF16_BOM: u16 = 0xFEFF;

const STOP_POLL: Duration = Duration::from_millis(100);

fn programs() -> Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("Programs").join("mcp-relay"))
        .context("LOCALAPPDATA is not set")
}

pub(super) fn definition_path() -> Result<PathBuf> {
    Ok(programs()?.join("mcp-relay-task.xml"))
}

pub(super) fn service_binary() -> Result<PathBuf> {
    Ok(programs()?.join("mcp-relay.exe"))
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
            out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
        } else {
            out.extend(std::iter::repeat_n('\\', slashes));
        }
        out.push(c);
        slashes = 0;
    }

    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

pub(super) async fn definition(args: &[String]) -> Result<Vec<u8>> {
    let sid = current_user_sid().await?;
    render_definition(args, &sid)
}

fn render_definition(args: &[String], user_sid: &str) -> Result<Vec<u8>> {
    let (exe, rest) = args.split_first().context("service command missing")?;
    let user = xml(user_sid);
    let exe = xml(&quote(exe));
    let args = xml(&rest
        .iter()
        .map(|arg| quote(arg))
        .chain([String::from("--background")])
        .collect::<Vec<_>>()
        .join(" "));

    let text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><Triggers><RegistrationTrigger><Enabled>true</Enabled><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition></RegistrationTrigger><LogonTrigger><Enabled>true</Enabled><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><UserId>{user}</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><StartWhenAvailable>true</StartWhenAvailable><RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure><IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd></IdleSettings><Hidden>true</Hidden></Settings><Actions Context=\"Author\"><Exec><Command>{exe}</Command><Arguments>{args}</Arguments></Exec></Actions></Task>\r\n"
    );

    Ok([UTF16_BOM]
        .into_iter()
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect())
}

async fn current_user_sid() -> Result<String> {
    let output = tokio::process::Command::new("whoami")
        .args(["/user", concat!("/f", "o"), "csv", "/nh"])
        .output()
        .await
        .context("run whoami to resolve current user SID")?;

    if !output.status.success() {
        bail!(
            "whoami failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    parse_whoami_sid(&String::from_utf8_lossy(&output.stdout))
}

fn parse_whoami_sid(output: &str) -> Result<String> {
    let line = output
        .lines()
        .find(|line| !line.trim().is_empty())
        .context("whoami returned no user record")?
        .trim();
    let rest = line
        .strip_suffix('"')
        .context("unexpected whoami CSV format")?;
    let (_, sid) = rest
        .rsplit_once("\",\"")
        .context("unexpected whoami CSV columns")?;

    if !sid.starts_with("S-")
        || sid.len() <= 2
        || sid.contains("--")
        || !sid[2..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
        || !sid
            .bytes()
            .next_back()
            .is_some_and(|byte| byte.is_ascii_digit())
    {
        bail!("invalid SID from whoami");
    }

    Ok(sid.to_owned())
}

pub(super) async fn install(path: &Path, listen: SocketAddr) -> Result<()> {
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

pub(super) async fn restart(listen: SocketAddr) -> Result<()> {
    stop(listen).await;
    command("schtasks", &["/Run", "/TN", TASK]).await
}

pub(super) async fn uninstall() {
    let _ = command("schtasks", &["/End", "/TN", TASK]).await;
    let _ = command("schtasks", &["/Delete", "/TN", TASK, "/F"]).await;
}

async fn stop(listen: SocketAddr) {
    let _ = command("schtasks", &["/End", "/TN", TASK]).await;

    let deadline = tokio::time::Instant::now() + crate::server::SHUTDOWN_DRAIN;
    while tokio::net::TcpListener::bind(listen).await.is_err()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(STOP_POLL).await;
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

    #[tokio::test]
    async fn task_definition_is_utf16_and_runs_with_the_interactive_token() {
        let sid = current_user_sid().await.unwrap();
        assert!(sid.starts_with("S-"), "{sid}");

        let bytes = definition(&[
            "C:\\my tool\\mcp-relay.exe".into(),
            "--home".into(),
            "C:\\a & b".into(),
            "serve".into(),
        ])
        .await
        .unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);

        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16(&units).unwrap();

        assert!(text.contains("encoding=\"UTF-16\""));
        assert!(text.contains("<RegistrationTrigger><Enabled>true</Enabled><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition></RegistrationTrigger>"));
        assert!(text.contains(&format!("<UserId>{sid}</UserId>")));
        assert!(text.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(text.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(text.contains("<Command>&quot;C:\\my tool\\mcp-relay.exe&quot;</Command>"));
        assert!(text.contains("&quot;C:\\a &amp; b&quot;"));
        assert!(text.contains("&quot;serve&quot; --background</Arguments>"));
    }

    #[test]
    fn whoami_csv_parser_extracts_local_and_entra_sids() {
        assert_eq!(
            parse_whoami_sid("\"HOST\\runneradmin\",\"S-1-5-21-1-2-3-500\"\r\n").unwrap(),
            "S-1-5-21-1-2-3-500"
        );
        assert_eq!(
            parse_whoami_sid("\"azuread\\john, \"\"doe\"\"\",\"S-1-12-1-10-20-30-40\"\r\n")
                .unwrap(),
            "S-1-12-1-10-20-30-40"
        );

        for bad in ["", "no-quotes", "\"user\",\"not-a-sid\"", "\"user\",\"S-\""] {
            assert!(parse_whoami_sid(bad).is_err(), "{bad:?}");
        }
    }
}
