use crate::config::CONFIG;
use crate::utils::ModelRef;
use secrecy::ExposeSecret;
use std::collections::HashMap;

pub fn get_environment(additional: HashMap<String, String>) -> HashMap<String, String> {
    [
        CONFIG
            .huggingface_token
            .as_ref()
            .map(|ht| ("HF_TOKEN".to_string(), ht.expose_secret().clone())),
        Some(("HF_HOME".to_string(), "/models".to_string())),
    ]
    .into_iter()
    .flatten()
    .chain(additional)
    .collect()
}

pub fn is_safe_shell_arg(s: &str) -> bool {
    ModelRef::is_safe_path_or_rev(s)
}

pub fn validate_model_path_and_rev(model: &ModelRef) -> Result<(), &'static str> {
    model.validate_path_and_rev()
}

pub fn escape_shell_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let is_safe = arg.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '/' | '=' | ':' | '+' | '@' | ',' | '%')
    });
    if is_safe {
        arg.to_string()
    } else {
        let mut escaped = String::with_capacity(arg.len() + 2);
        escaped.push('\'');
        for c in arg.chars() {
            if c == '\'' {
                escaped.push_str("'\\''");
            } else {
                escaped.push(c);
            }
        }
        escaped.push('\'');
        escaped
    }
}

pub fn escape_shell_args<T: AsRef<str>>(args: &[T]) -> String {
    args.iter()
        .map(|a| escape_shell_arg(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn get_gguf_download_command(model: &ModelRef) -> Vec<String> {
    validate_model_path_and_rev(model).expect("Unsafe shell characters in model path or revision");

    let mut download_parts = vec![
        "hf".to_string(),
        "download".to_string(),
        escape_shell_arg(&model.get_hf_id()),
    ];
    if let Some(path) = &model.path {
        download_parts.push("--include".to_string());
        download_parts.push(escape_shell_arg(path));
    }
    if let Some(rev) = &model.rev {
        download_parts.push("--revision".to_string());
        download_parts.push(escape_shell_arg(rev));
    }

    vec![
        "export".to_string(),
        format!("MODEL_PATH=$({})", download_parts.join(" ")),
        "&&".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_shell_arg_validation() {
        assert!(is_safe_shell_arg("model.gguf"));
        assert!(is_safe_shell_arg("subdir/model-q4_0.gguf"));
        assert!(is_safe_shell_arg("v1.0.0"));
        assert!(is_safe_shell_arg("main"));
        assert!(is_safe_shell_arg("refs/tags/release-1"));

        assert!(!is_safe_shell_arg(""));
        assert!(!is_safe_shell_arg("model.gguf;rm -rf /"));
        assert!(!is_safe_shell_arg("model.gguf)"));
        assert!(!is_safe_shell_arg("$(whoami)"));
        assert!(!is_safe_shell_arg("`whoami`"));
        assert!(!is_safe_shell_arg("model && evil"));
        assert!(!is_safe_shell_arg("model | evil"));
        assert!(!is_safe_shell_arg("model>out"));
        assert!(!is_safe_shell_arg("model name.gguf"));
        assert!(!is_safe_shell_arg("../etc/passwd"));
        assert!(!is_safe_shell_arg("sub/../model.gguf"));
    }

    #[test]
    fn test_escape_shell_arg() {
        assert_eq!(escape_shell_arg(""), "''");
        assert_eq!(escape_shell_arg("hello"), "hello");
        assert_eq!(escape_shell_arg("--port=80"), "--port=80");
        assert_eq!(escape_shell_arg("meta-llama/Llama-2-7b"), "meta-llama/Llama-2-7b");
        assert_eq!(escape_shell_arg("hello world"), "'hello world'");
        assert_eq!(escape_shell_arg("it's"), "'it'\\''s'");
        assert_eq!(escape_shell_arg("$(whoami)"), "'$(whoami)'");
        assert_eq!(escape_shell_arg("foo;bar"), "'foo;bar'");
    }

    #[test]
    fn test_escape_shell_args() {
        let args = vec![
            "-c".to_string(),
            "export MODEL_PATH=$(hf download x) && python3 -m vllm".to_string(),
        ];
        let escaped = escape_shell_args(&args);
        assert_eq!(
            escaped,
            "-c 'export MODEL_PATH=$(hf download x) && python3 -m vllm'"
        );
    }

    #[test]
    fn test_get_gguf_download_command_formatting() {
        let model: ModelRef = "meta-llama/Llama-2-7b/model.gguf@G4".parse().unwrap();
        let cmd = get_gguf_download_command(&model);
        assert_eq!(
            cmd,
            vec![
                "export".to_string(),
                "MODEL_PATH=$(hf download meta-llama/Llama-2-7b --include model.gguf)".to_string(),
                "&&".to_string(),
            ]
        );

        let model_with_rev: ModelRef = "meta-llama/Llama-2-7b:main/model.gguf@G4".parse().unwrap();
        let cmd_with_rev = get_gguf_download_command(&model_with_rev);
        assert_eq!(
            cmd_with_rev,
            vec![
                "export".to_string(),
                "MODEL_PATH=$(hf download meta-llama/Llama-2-7b --include model.gguf --revision main)".to_string(),
                "&&".to_string(),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "Unsafe shell characters")]
    fn test_get_gguf_download_command_rejects_unsafe_path() {
        let model = ModelRef {
            org: "meta-llama".to_string(),
            repo: "Llama-2-7b".to_string(),
            rev: None,
            path: Some("model.gguf); rm -rf /; (".to_string()),
            param_count: None,
            quant: None,
            param_count_inferred: None,
            quant_inferred: None,
        };
        get_gguf_download_command(&model);
    }

    #[test]
    #[should_panic(expected = "Unsafe shell characters")]
    fn test_get_gguf_download_command_rejects_unsafe_rev() {
        let model = ModelRef {
            org: "meta-llama".to_string(),
            repo: "Llama-2-7b".to_string(),
            rev: Some("main; evil_command".to_string()),
            path: Some("model.gguf".to_string()),
            param_count: None,
            quant: None,
            param_count_inferred: None,
            quant_inferred: None,
        };
        get_gguf_download_command(&model);
    }
}
