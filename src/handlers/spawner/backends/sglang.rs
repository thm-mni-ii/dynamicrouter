use crate::db::backend::{BackendModelRecord, BackendUseFor};
use crate::handlers::spawner::backends::common::get_gguf_download_command;
use crate::handlers::spawner::backends::{Backend, common};
use crate::utils::{ModelRef, QuantType};
use std::collections::HashMap;

pub struct SglangBackend {
    id: String,
    image: String,
    use_for: BackendUseFor,
    model_config: BackendModelRecord,
}

impl SglangBackend {
    pub fn new(
        id: &str,
        image: &str,
        use_for: BackendUseFor,
        model_config: BackendModelRecord,
    ) -> Self {
        SglangBackend {
            id: id.to_string(),
            image: image.to_string(),
            use_for,
            model_config,
        }
    }
}

impl Backend for SglangBackend {
    fn get_id(&self) -> String {
        self.id.clone()
    }
    fn get_image(&self) -> String {
        self.image.clone()
    }

    fn is_supported(&self, model: &ModelRef) -> bool {
        match model.get_quant() {
            QuantType::FP32
            | QuantType::FP16
            | QuantType::FP8
            | QuantType::FP4
            | QuantType::Awq
            | QuantType::Gguf(_) => true,
        }
    }

    fn should_be_used_for(&self, model: &ModelRef) -> bool {
        self.is_supported(model) && self.use_for.should_be_used_for(model.get_quant())
    }

    fn get_args(&self, model: &ModelRef, gpu_count: u8) -> Vec<String> {
        common::validate_model_path_and_rev(model)
            .expect("Unsafe shell characters in model path or revision");

        let mut args = if let QuantType::Gguf(_) = model.get_quant() {
            get_gguf_download_command(model)
        } else {
            Vec::new()
        };
        args.append(&mut vec![
            "python3".to_string(),
            "-m".to_string(),
            "sglang.launch_server".to_string(),
            "--model-path".to_string(),
            if matches!(model.get_quant(), QuantType::Gguf(_)) {
                let path = model.path.as_deref().unwrap_or_default();
                format!("\"$MODEL_PATH/{path}\"")
            } else {
                model.get_hf_id_with_path()
            },
            "--tp".to_string(),
            gpu_count.to_string(),
            "--host".to_string(),
            "0.0.0.0".to_string(),
            "--port".to_string(),
            "80".to_string(),
        ]);

        if let Some(rev) = &model.rev {
            args.append(&mut vec!["--revision".to_string(), rev.clone()]);
        }

        match &model.get_quant() {
            QuantType::FP8 => {
                args.append(&mut vec!["--quantization".to_string(), "fp8".to_string()]);
            }
            QuantType::FP4 => args.append(&mut vec![
                "--quantization".to_string(),
                "bitsandbytes".to_string(),
            ]),
            QuantType::Awq => {
                args.append(&mut vec![
                    "--quantization".to_string(),
                    "awq".to_string(),
                    "--dtype".to_string(),
                    "float16".to_string(),
                ]);
            }
            QuantType::Gguf(_) => {
                args.append(&mut vec!["--quantization".to_string(), "gguf".to_string()]);
            }
            QuantType::FP16 => {}
            qt => panic!("quant type {qt:?} not supported by this backend."),
        }

        if let Some(ctx_length) = self.model_config.ctx_length {
            args.append(&mut vec![
                "--context-length".to_string(),
                ctx_length.to_string(),
            ]);
        }
        args.append(&mut self.model_config.arguments.clone());

        match model.get_quant() {
            QuantType::Gguf(_) => {
                let download_prefix = args[..3].join(" ");
                let server_args = &args[3..];
                let server_escaped: Vec<String> = server_args
                    .iter()
                    .map(|arg| {
                        if arg.starts_with("\"$MODEL_PATH") || arg.starts_with("$MODEL_PATH") {
                            arg.clone()
                        } else {
                            common::escape_shell_arg(arg)
                        }
                    })
                    .collect();
                vec![
                    "bash".to_string(),
                    "-c".to_string(),
                    format!("{download_prefix} {}", server_escaped.join(" ")),
                ]
            }
            _ => args,
        }
    }

    fn get_entrypoint(&self, _model: &ModelRef) -> Option<Vec<String>> {
        None
    }

    fn get_mount(&self, _model: &ModelRef) -> (String, String) {
        ("models".to_string(), "/models".to_string())
    }

    fn get_cache_mount(&self, _model: &ModelRef) -> Option<(String, String)> {
        None
    }

    fn get_environment(&self, _model: &ModelRef) -> HashMap<String, String> {
        common::get_environment(self.model_config.environment_variables.clone())
    }
}
