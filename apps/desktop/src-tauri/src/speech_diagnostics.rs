use super::{permission_name, SpeechSource};
use coosenpai_core::ports::{RuntimeLogger, SpeechPermissions};

pub(crate) enum SpeechStage {
    Starting(SpeechSource),
    PermissionRequest,
    Permissions(SpeechPermissions),
    HelperStart,
    Recording {
        engine: coosenpai_core::ports::SpeechRecognitionEngine,
    },
    FinalReceived {
        chars: usize,
    },
    Confirming {
        chars: usize,
    },
    Failed,
}

pub(crate) fn log_stage(logger: &dyn RuntimeLogger, generation: u64, stage: SpeechStage) {
    let level = if matches!(stage, SpeechStage::Failed) {
        "WARN"
    } else {
        "INFO"
    };
    let detail = match stage {
        SpeechStage::Starting(source) => format!("starting source={}", source.as_str()),
        SpeechStage::PermissionRequest => "permission-request".to_owned(),
        SpeechStage::Permissions(permissions) => format!(
            "permissions microphone={} recognition={}",
            permission_name(permissions.microphone),
            permission_name(permissions.recognition),
        ),
        SpeechStage::HelperStart => "helper-start".to_owned(),
        SpeechStage::Recording { engine } => format!("recording engine={engine:?}"),
        SpeechStage::FinalReceived { chars } => format!("final-received chars={chars}"),
        SpeechStage::Confirming { chars } => format!("confirming chars={chars}"),
        SpeechStage::Failed => "failed".to_owned(),
    };
    let _ = logger.write(
        level,
        &format!("音声入力: generation={generation} stage={detail}"),
    );
}

#[derive(Default)]
pub(super) struct SessionDiagnostics {
    active: Option<(u64, std::time::Instant, &'static str)>,
}

impl SessionDiagnostics {
    pub(super) fn begin(
        &mut self,
        logger: &dyn RuntimeLogger,
        generation: u64,
        mode: &str,
        input_device: &str,
    ) {
        self.active = Some((generation, std::time::Instant::now(), "user-finish"));
        let _ = logger.write("INFO", &format!("speech: event=start generation={generation} mode={mode} input_device={input_device:?}"));
    }

    pub(super) fn reason(&mut self, generation: u64, reason: &'static str) {
        if let Some((current, _, value)) = &mut self.active {
            if *current == generation {
                *value = reason;
            }
        }
    }

    pub(super) fn failure(
        &mut self,
        logger: &dyn RuntimeLogger,
        generation: u64,
        kind: &str,
        message: &str,
    ) {
        let _ = logger.write(
            "WARN",
            &format!("speech: event=error generation={generation} kind={kind} message={message:?}"),
        );
        if let Some((current, _, reason)) = &mut self.active {
            if *current == generation && *reason == "user-finish" {
                *reason = if matches!(kind, "input-device" | "input-device-stopped") {
                    "input-device"
                } else {
                    "error"
                };
            }
        }
    }

    pub(super) fn end(&mut self, logger: &dyn RuntimeLogger, generation: u64, cancelled: bool) {
        if !self
            .active
            .as_ref()
            .is_some_and(|(current, _, _)| *current == generation)
        {
            return;
        }
        let (_, started, reason) = self.active.take().expect("active recording");
        let elapsed_ms = started.elapsed().as_millis();
        if cancelled {
            let _ = logger.write("INFO", &format!("speech: event=cancel generation={generation} elapsed_ms={elapsed_ms} reason=user-cancel"));
        }
        let reason = if cancelled { "user-cancel" } else { reason };
        let _ = logger.write(
            "INFO",
            &format!(
                "speech: event=end generation={generation} elapsed_ms={elapsed_ms} reason={reason}"
            ),
        );
    }
}
