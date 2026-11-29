use async_trait::async_trait;
use coosenpai_core::interactive_process::{
    InteractiveProcess, InteractiveProcessEvent, InteractiveProcessRequest,
};
use coosenpai_core::ports::{
    PortError, RuntimeLogger, SpeechCommand, SpeechEvent, SpeechPort, SpeechSession,
};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct MacSpeech {
    helper: PathBuf,
    debug_dump_wav: Option<PathBuf>,
    logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
}

impl MacSpeech {
    pub fn with_logger(mut self, logger: std::sync::Arc<dyn RuntimeLogger>) -> Self {
        self.logger = Some(logger);
        self
    }
    pub fn new(helper: PathBuf, debug_dump_wav: Option<PathBuf>) -> Self {
        Self {
            helper,
            debug_dump_wav,
            logger: None,
        }
    }
}

#[async_trait]
impl SpeechPort for MacSpeech {
    async fn start(
        &self,
        locale: &str,
        input_device: &str,
        mode: &str,
        cancellation: CancellationToken,
    ) -> Result<SpeechSession, PortError> {
        let mut args = vec![
            "--locale".to_owned(),
            locale.to_owned(),
            "--input-device".to_owned(),
            input_device.to_owned(),
            "--mode".to_owned(),
            mode.to_owned(),
        ];
        if let Some(path) = &self.debug_dump_wav {
            let path_text = path
                .to_str()
                .filter(|_| {
                    path.is_absolute()
                        && path
                            .extension()
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
                })
                .ok_or_else(|| {
                    PortError::Unavailable(
                        "音声の診断用 WAV 保存先には UTF-8 の絶対パスと .wav 拡張子が必要です"
                            .to_owned(),
                    )
                })?;
            args.extend(["--debug-dump-wav".to_owned(), path_text.to_owned()]);
        }
        let process = InteractiveProcess::spawn(
            InteractiveProcessRequest {
                executable: self.helper.clone(),
                args,
                env: Vec::new(),
                cwd: None,
            },
            cancellation,
        )
        .await
        .map_err(process_error)?;
        let (command_tx, command_rx) = mpsc::channel(4);
        let (event_tx, event_rx) = mpsc::channel(32);
        tokio::spawn(run_session(
            process,
            command_rx,
            event_tx,
            self.logger.clone(),
        ));
        Ok(SpeechSession::from_channels(command_tx, event_rx))
    }
}

async fn run_session(
    mut process: InteractiveProcess,
    mut commands: mpsc::Receiver<SpeechCommand>,
    events: mpsc::Sender<Result<SpeechEvent, PortError>>,
    logger: Option<std::sync::Arc<dyn RuntimeLogger>>,
) {
    let control = process.control();
    let mut terminal_event_seen = false;
    let mut protocol_closed = false;
    loop {
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(SpeechCommand::Finish) => {
                    if let Err(error) = control.write_line(br#"{"op":"finish"}"#.to_vec()).await {
                        let _ = events.send(Err(process_error(error))).await;
                        let _ = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                        return;
                    }
                }
                Some(SpeechCommand::Cancel { completed }) => {
                    let result = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                    let _ = events.send(Ok(SpeechEvent::Closed)).await;
                    let _ = completed.send(result);
                    return;
                }
                None => {
                    let _ = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                    return;
                }
            },
            event = process.next_event() => match event {
                Some(Ok(InteractiveProcessEvent::StdoutLine(line))) => {
                    match serde_json::from_slice::<SpeechEvent>(&line) {
                        Ok(event) => {
                            if protocol_closed {
                                continue;
                            }
                            let closed = matches!(&event, SpeechEvent::Closed);
                            let terminal = matches!(
                                &event,
                                SpeechEvent::Final { .. }
                                    | SpeechEvent::Error { .. }
                                    | SpeechEvent::Closed
                            );
                            if terminal_event_seen && !closed {
                                continue;
                            }
                            if terminal && !closed {
                                terminal_event_seen = true;
                            }
                            let sent = events.send(Ok(event)).await.is_ok();
                            if closed {
                                // closed はプロトコル通知であり、子プロセスの回収完了ではない。
                                protocol_closed = true;
                                continue;
                            }
                            if !sent {
                                let _ = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                                return;
                            }
                        }
                        Err(_) => {
                            let _ = events.send(Err(PortError::Unavailable(
                                "音声認識 helper が不正な応答を返しました".to_owned(),
                            ))).await;
                            let _ = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                            return;
                        }
                    }
                }
                Some(Ok(InteractiveProcessEvent::StderrLine(line))) => {
                    if let Some(logger) = &logger { log_speech_stderr(logger.as_ref(), &line); }
                }
                Some(Ok(InteractiveProcessEvent::Exited { status, stderr })) => {
                    if !protocol_closed {
                        if status == Some(0) {
                            let _ = events.send(Ok(SpeechEvent::Closed)).await;
                        } else {
                            let detail = String::from_utf8_lossy(&stderr);
                            let detail = detail.lines().filter_map(speech_stderr_diagnostic)
                                .collect::<Vec<_>>().join("\n");
                            let detail = detail.trim().chars().take(300).collect::<String>();
                            let message = if detail.is_empty() {
                                "音声認識 helper が異常終了しました".to_owned()
                            } else {
                                format!("音声認識 helper が異常終了しました: {detail}")
                            };
                            let _ = events.send(Err(PortError::Unavailable(message))).await;
                        }
                    }
                    return;
                }
                Some(Err(error)) => {
                    let _ = events.send(Err(process_error(error))).await;
                    let _ = cancel_and_reap(&mut process, &control, logger.as_deref()).await;
                    return;
                }
                None => return,
            }
        }
    }
}

async fn cancel_and_reap(
    process: &mut InteractiveProcess,
    control: &coosenpai_core::interactive_process::InteractiveProcessControl,
    logger: Option<&dyn RuntimeLogger>,
) -> Result<(), PortError> {
    let _ = control.write_line(br#"{"op":"cancel"}"#.to_vec()).await;
    let mut wait_error = control.terminate(false).await.err().map(process_error);
    while let Some(event) = process.next_event().await {
        match event {
            Ok(InteractiveProcessEvent::Exited { .. }) => {
                return wait_error.map_or(Ok(()), Err);
            }
            Ok(InteractiveProcessEvent::StdoutLine(_)) => {}
            Ok(InteractiveProcessEvent::StderrLine(line)) => {
                if let Some(logger) = logger {
                    log_speech_stderr(logger, &line);
                }
            }
            Err(error) => {
                if wait_error.is_none() {
                    wait_error = Some(process_error(error));
                }
            }
        }
    }
    Err(wait_error.unwrap_or_else(|| {
        PortError::Unavailable("音声認識 helper の終了を確認できませんでした".to_owned())
    }))
}

fn process_error(error: impl std::fmt::Display) -> PortError {
    PortError::Unavailable(format!("音声認識 helper の実行に失敗しました: {error}"))
}

fn log_speech_stderr(logger: &dyn RuntimeLogger, line: &[u8]) {
    let message = String::from_utf8_lossy(line);
    if let Some(message) = speech_stderr_diagnostic(&message) {
        let _ = logger.write(
            "INFO",
            &format!(
                "speech-helper: {}",
                message.trim_start_matches("speech ").trim()
            ),
        );
    }
}

fn speech_stderr_diagnostic(line: &str) -> Option<&str> {
    // WAV 診断の debug-recognition は本文を含むため、通常ログと異常終了の両方から除外する。
    line.starts_with("speech event=").then_some(line)
}
