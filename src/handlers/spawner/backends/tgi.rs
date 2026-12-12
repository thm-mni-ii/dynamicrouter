use crate::db::backend::{BackendModelRecord, BackendUseFor};
use crate::handlers::spawner::backends::{Backend, common};
use crate::utils::{ModelRef, QuantType};
use std::collections::HashMap;

pub struct TgiBackend {
    id: String,
    image: String,
    use_for: BackendUseFor,
    model_config: BackendModelRecord,
}

impl TgiBackend {
    pub fn new(
        id: &str,
        image: &str,
        use_for: BackendUseFor,
        model_config: BackendModelRecord,
    ) -> Self {
        TgiBackend {
            id: id.to_string(),
            image: image.to_string(),
            use_for,
            model_config,
        }
    }
}

impl Backend for TgiBackend {
    fn get_id(&self) -> String {
        self.id.clone()
    }

    fn get_image(&self) -> String {
        self.image.clone()
    }

    fn is_supported(&self, model: &ModelRef) -> bool {
        match model.get_quant() {
            QuantType::FP32 | QuantType::FP16 | QuantType::FP8 | QuantType::FP4 => true,
            QuantType::Gguf(_) | QuantType::Awq => false,
        }
    }

    fn should_be_used_for(&self, model: &ModelRef) -> bool {
        self.is_supported(model) && self.use_for.should_be_used_for(model.get_quant())
    }

    fn get_args(&self, model: &ModelRef, _gpu_count: u8) -> Vec<String> {
        common::validate_model_path_and_rev(model)
            .expect("Unsafe shell characters in model path or revision");

        let mut args = Vec::new();
        args.append(&mut vec!["--model-id".to_string(), model.get_hf_id()]);

        if let Some(rev) = &model.rev {
            args.append(&mut vec!["--revision".to_string(), rev.clone()]);
        }

        match &model.get_quant() {
            QuantType::FP8 => {
                args.append(&mut vec!["--quantize".to_string(), "fp8".to_string()]);
            }
            QuantType::FP4 => args.append(&mut vec![
                "--quantize".to_string(),
                "bitsandbytes-fp4".to_string(),
            ]),
            QuantType::FP16 => {}
            qt => panic!("quant type {qt:?} not supported by this backend."),
        }

        args.append(&mut self.model_config.arguments.clone());

        args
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
