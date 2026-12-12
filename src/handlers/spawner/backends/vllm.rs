use crate::db::backend::{BackendModelRecord, BackendUseFor};
use crate::handlers::spawner::backends::common::get_gguf_download_command;
use crate::handlers::spawner::backends::{Backend, common};
use crate::utils::{ModelRef, QuantType};
use std::collections::HashMap;

pub struct VllmBackend {
    id: String,
    image: String,
    use_for: BackendUseFor,
    model_config: BackendModelRecord,
}

impl VllmBackend {
    pub fn new(
        id: &str,
        image: &str,
        use_for: BackendUseFor,
        model_config: BackendModelRecord,
    ) -> Self {
        VllmBackend {
            id: id.to_string(),
            image: image.to_string(),
            use_for,
            model_config,
        }
    }
}

impl Backend for VllmBackend {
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
            let mut args = get_gguf_download_command(model);
            args.append(&mut vec![
                "python3".to_string(),
                "-m".to_string(),
                "vllm.entrypoints.openai.api_server".to_string(),
            ]);
            args
        } else {
            Vec::new()
        };
        args.append(&mut vec![
            "--port".to_string(),
            "80".to_string(),
            "--tensor-parallel-size".to_string(),
            gpu_count.to_string(),
        ]);

        args.append(&mut vec![match &model.get_quant() {
            QuantType::Gguf(_) => {
                let path = model.path.as_deref().unwrap_or_default();
                format!("\"$MODEL_PATH/{path}\"")
            }
            _ => model.get_hf_id(),
        }]);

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
                args.append(&mut vec!["--quantization".to_string(), "awq".to_string()]);
            }
            QuantType::Gguf(_) => {
                args.append(&mut vec!["--quantization".to_string(), "gguf".to_string()]);
            }
            QuantType::FP16 => {}
            qt => panic!("quant type {qt:?} not supported by this backend."),
        }

        if let Some(ctx_length) = self.model_config.ctx_length {
            args.append(&mut vec![
                "--max-model-len".to_string(),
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
                    "-c".to_string(),
                    format!("{download_prefix} {}", server_escaped.join(" ")),
                ]
            }
            _ => args,
        }
    }

    fn get_entrypoint(&self, model: &ModelRef) -> Option<Vec<String>> {
        match model.get_quant() {
            QuantType::Gguf(_) => Some(vec!["/bin/bash".to_string()]),
            _ => None,
        }
    }

    fn get_mount(&self, _model: &ModelRef) -> (String, String) {
        ("models".to_string(), "/models".to_string())
    }

    fn get_cache_mount(&self, _model: &ModelRef) -> Option<(String, String)> {
        Some(("vllm".to_string(), "/root/.cache/vllm".to_string()))
    }

    fn get_environment(&self, _model: &ModelRef) -> HashMap<String, String> {
        common::get_environment(self.model_config.environment_variables.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vllm_get_args_gguf_formatting() {
        let backend = VllmBackend::new(
            "vllm-test",
            "vllm/vllm-openai:latest",
            BackendUseFor::default(),
            BackendModelRecord::default(),
        );
        let model: ModelRef = "meta-llama/Llama-2-7b/model.gguf@G4".parse().unwrap();
        let args = backend.get_args(&model, 1);
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-c");
        assert!(
            args[1].starts_with("export MODEL_PATH=$(hf download meta-llama/Llama-2-7b --include model.gguf) &&")
        );
        assert!(args[1].contains("\"$MODEL_PATH/model.gguf\""));
        assert!(args[1].contains("--quantization gguf"));
    }

    #[test]
    #[should_panic(expected = "Unsafe shell characters")]
    fn test_vllm_get_args_rejects_unsafe_model() {
        let backend = VllmBackend::new(
            "vllm-test",
            "vllm/vllm-openai:latest",
            BackendUseFor::default(),
            BackendModelRecord::default(),
        );
        let model = ModelRef {
            org: "meta-llama".to_string(),
            repo: "Llama-2-7b".to_string(),
            rev: None,
            path: Some("model.gguf; touch /tmp/pwned".to_string()),
            param_count: None,
            quant: Some(QuantType::Gguf(4)),
            param_count_inferred: None,
            quant_inferred: None,
        };
        backend.get_args(&model, 1);
    }
}
