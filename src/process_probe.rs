//! 時間制限を設けてパッケージマネージャーの設定や lock の内容を照会する。
use std::io;
use std::process::{Command, Output, Stdio};

/// 呼び出し側が時間切れなどで照会を中断したら、プロセスも終了させる。
pub(crate) async fn output(mut command: Command) -> io::Result<Output> {
    command.stdin(Stdio::null());
    #[cfg(not(windows))]
    return tokio::process::Command::from(command)
        .kill_on_drop(true)
        .output()
        .await;
    #[cfg(windows)]
    windows::output(command).await
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::{ChildExt, CommandExt};
    use std::ptr::null;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, ResumeThread};

    pub(super) async fn output(mut command: Command) -> io::Result<Output> {
        // .cmd の起動直後に孫が job の外へ出る隙を作らないよう、割り当てるまで停止しておく。
        let job = create_job()?;
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_SUSPENDED)
            .spawn()?;
        if let Err(error) = assign_and_resume(&job, &child) {
            // job に入れられなかった場合も、停止中の子を残さない。
            let _ = child.kill();
            return Err(error);
        }

        // job は待機スレッドに渡さない。future が破棄されると job が閉じられ、
        // パイプを引き継いだ孫も終了するので、出力の読み取りも終わる (#329)。
        tokio::task::spawn_blocking(move || child.wait_with_output()).await?
    }

    fn create_job() -> io::Result<OwnedHandle> {
        // SAFETY: 名前も継承可能なセキュリティ属性も指定しない。
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 成功した CreateJobObjectW のハンドルの所有権を一度だけ移す。
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: job は有効で、情報クラスと構造体の型とサイズが一致する。
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn assign_and_resume(job: &OwnedHandle, child: &std::process::Child) -> io::Result<()> {
        // SAFETY: job と子のプロセスのハンドルを呼び出し中だけ借りる。
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CREATE_SUSPENDED で起動した子が持つメインスレッドのハンドルを借りる。
        if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn closes_stdin_and_captures_both_streams() {
        let mut command = Command::new("cmd.exe");
        command.stdin(File::open("Cargo.toml").unwrap()).args([
            "/d",
            "/c",
            "set /p input=&&exit /b 1&echo graph&echo warning>&2&exit /b 7",
        ]);
        let result = output(command).await.unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout, b"graph\r\n");
        assert_eq!(result.stderr, b"warning\r\n");
    }

    #[tokio::test]
    async fn timeout_stops_descendants() {
        // cmd.exe 経由でもう一度このテストを起動し、孫が出力パイプを持ったまま待つ。
        // ファイルを排他で開いている間は孫が生きている。失敗しても 10 秒で終了する。
        if let Some(path) = std::env::var_os("DEPUP_TEST_PROBE_MARKER") {
            let _marker = File::options()
                .create_new(true)
                .write(true)
                .share_mode(0)
                .open(path)
                .unwrap();
            sleep(Duration::from_secs(10)).await;
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("running");
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new("cmd.exe");
        command
            .current_dir(exe.parent().unwrap())
            .env("DEPUP_TEST_PROBE_MARKER", &marker)
            .args(["/d", "/c"])
            .arg(std::path::Path::new(".").join(exe.file_name().unwrap()))
            .args(["--exact", "process_probe::tests::timeout_stops_descendants"]);

        let mut pending = Box::pin(output(command));
        tokio::select! {
            result = &mut pending => panic!("probe exited before timeout: {result:?}"),
            _ = sleep(Duration::from_secs(15)) => panic!("grandchild did not start"),
            _ = async {
                while !marker.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        assert!(timeout(Duration::from_millis(50), pending).await.is_err());
        timeout(Duration::from_secs(3), async {
            while File::open(&marker).is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("grandchild still running after timeout");
    }
}
