pub mod glob;
pub mod huggingface;
pub mod logging;
pub mod response;

pub use glob::{is_any_group_allowed, is_glob_pattern, is_model_allowed, is_user_allowed, matches_glob};

use crate::utils::huggingface::HfModel;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt::{Debug, Display, Formatter};
use std::num::TryFromIntError;
use std::str::FromStr;

static MODEL_REF_REGEXP: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:([^/:]+)/)?([^/:#@]+)(?::([^/#@]+))?(?:/([^#@]+))?(?:#([^@]+))?(?:@(.+))?$")
        .unwrap()
});
static QUANT_REGEXP: Lazy<Regex> = Lazy::new(|| Regex::new(r"^([Gg])(\d{1,2})$").unwrap());
static PARAMETER_COUNT_EXTRACTION_REGEXP: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d+[BMbm]").unwrap());
static QUANT_PATH_EXTRACTION_REGEXP: Lazy<Regex> = Lazy::new(|| Regex::new(r"[qQ](\d+)").unwrap());
static QUANT_REPO_EXTRACTION_REGEXP: Lazy<Regex> = Lazy::new(|| Regex::new(r"AWQ|awq").unwrap());

#[derive(Debug, Clone)]
pub struct ModelRef {
    pub org: String,
    pub repo: String,
    pub rev: Option<String>,
    pub path: Option<String>,
    pub param_count: Option<ParameterCount>,
    pub quant: Option<QuantType>,
    pub param_count_inferred: Option<ParameterCount>,
    pub quant_inferred: Option<QuantType>,
}

impl FromStr for ModelRef {
    type Err = ModelRefParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let res = MODEL_REF_REGEXP
            .captures(s)
            .ok_or(ModelRefParseError::InvalidModelRef())?;
        let org = res
            .get(1)
            .map_or_else(String::new, |m| m.as_str().to_string());
        let repo = res
            .get(2)
            .ok_or(ModelRefParseError::InvalidModelRef())?
            .as_str()
            .to_string();
        let rev = res.get(3).map(|m| m.as_str().to_string());
        if let Some(ref r) = rev {
            if !Self::is_safe_path_or_rev(r) {
                return Err(ModelRefParseError::InvalidModelRef());
            }
        }
        let path = res.get(4).map(|m| m.as_str().to_string());
        if let Some(ref p) = path {
            if !Self::is_safe_path_or_rev(p) {
                return Err(ModelRefParseError::InvalidModelRef());
            }
        }
        Ok(ModelRef {
            org,
            repo,
            rev,
            path,
            param_count: res.get(5).map(|m| m.as_str().parse()).transpose()?,
            quant: res.get(6).map(|m| m.as_str().parse()).transpose()?,
            param_count_inferred: res
                .get(0)
                .and_then(|m| PARAMETER_COUNT_EXTRACTION_REGEXP.find(m.as_str()))
                .map(|m| m.as_str().parse())
                .transpose()?,
            quant_inferred: res
                .get(4)
                .and_then(|m| QUANT_PATH_EXTRACTION_REGEXP.captures(m.as_str()))
                .and_then(|m| m.get(1))
                .and_then(|q| q.as_str().parse::<u8>().ok().map(QuantType::Gguf))
                .or_else(|| {
                    res.get(2).and_then(|m| {
                        if QUANT_REPO_EXTRACTION_REGEXP.is_match(m.as_str()) {
                            Some(QuantType::Awq)
                        } else {
                            None
                        }
                    })
                }),
        })
    }
}

impl ModelRef {
    pub fn is_safe_path_or_rev(s: &str) -> bool {
        !s.is_empty()
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' || c == '/')
    }

    pub fn validate_path_and_rev(&self) -> Result<(), &'static str> {
        if let Some(ref rev) = self.rev {
            if !Self::is_safe_path_or_rev(rev) {
                return Err("model revision contains unsafe shell characters");
            }
        }
        if let Some(ref path) = self.path {
            if !Self::is_safe_path_or_rev(path) {
                return Err("model path contains unsafe shell characters");
            }
        }
        Ok(())
    }

    pub fn get_hf_id(&self) -> String {
        if self.org.is_empty() {
            self.repo.clone()
        } else {
            format!("{}/{}", self.org, self.repo)
        }
    }
    pub fn get_hf_id_with_path(&self) -> String {
        let hf_id = self.get_hf_id();
        if let Some(path) = &self.path {
            format!("{hf_id}/{path}")
        } else {
            hf_id
        }
    }
    pub fn get_quant(&self) -> QuantType {
        self.quant
            .or(self.quant_inferred)
            .unwrap_or(QuantType::FP16)
    }
}

impl Display for ModelRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if !self.org.is_empty() {
            write!(f, "{}/", self.org)?;
        }
        write!(f, "{}", self.repo)?;
        if let Some(rev) = &self.rev {
            write!(f, ":{rev}")?;
        }
        if let Some(path) = &self.path {
            write!(f, "/{path}")?;
        }
        if let Some(param_count_explicit) = &self.param_count {
            write!(f, "#{param_count_explicit}")?;
        }
        if let Some(quant) = &self.quant {
            write!(f, "@{quant}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum QuantType {
    FP32,
    FP16,
    FP8,
    FP4,
    Awq,
    Gguf(u8),
}

impl QuantType {
    pub fn get_byte_size(self) -> f64 {
        match self {
            QuantType::FP32 => 4.0,
            QuantType::FP16 => 2.0,
            QuantType::FP8 => 1.0,
            QuantType::FP4 | QuantType::Awq => 0.5,
            QuantType::Gguf(q) => f64::from(q) / 8.0,
        }
    }
}

impl FromStr for QuantType {
    type Err = ModelRefParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "fp32" => QuantType::FP32,
            "fp16" => QuantType::FP16,
            "fp8" => QuantType::FP8,
            "fp4" => QuantType::FP4,
            "awq" => QuantType::Awq,
            oe => {
                let res = QUANT_REGEXP
                    .captures(oe)
                    .ok_or(ModelRefParseError::InvalidQuant())?;
                match res
                    .get(1)
                    .ok_or(ModelRefParseError::InvalidQuant())?
                    .as_str()
                    .to_uppercase()
                    .as_str()
                {
                    "G" => QuantType::Gguf(
                        res.get(2)
                            .ok_or(ModelRefParseError::InvalidQuant())?
                            .as_str()
                            .parse()
                            .map_err(|_| ModelRefParseError::InvalidQuant())?,
                    ),
                    _ => return Err(ModelRefParseError::InvalidModelRef()),
                }
            }
        })
    }
}

impl Serialize for QuantType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for QuantType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Display for QuantType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                QuantType::FP32 => "fp32".to_string(),
                QuantType::FP16 => "fp16".to_string(),
                QuantType::FP8 => "fp8".to_string(),
                QuantType::FP4 => "fp4".to_string(),
                QuantType::Awq => "awq".to_string(),
                QuantType::Gguf(size) => format!("G{size}"),
            }
        )
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ModelRefParseError {
    #[error("failed to parse model ref")]
    InvalidModelRef(),
    #[error("failed to parse quant")]
    InvalidQuant(),
    #[error("failed to parse parameter count")]
    InvalidParameterCount(),
}

const GIB_IN_BYTE: u64 = 1024_u64.pow(3);

#[derive(Copy, Clone, Debug, Ord, PartialOrd, Eq, PartialEq, Deserialize, Serialize, Default)]
#[repr(transparent)]
pub struct ByteSize(u64);

impl ByteSize {
    #[inline]
    pub fn from_bytes(bytes: u64) -> Self {
        ByteSize(bytes)
    }

    #[inline]
    pub fn from_gibibyte(gibibyte: u64) -> Self {
        ByteSize(gibibyte * GIB_IN_BYTE)
    }

    #[inline]
    pub fn to_gibibytes(self) -> f64 {
        self.0 as f64 / GIB_IN_BYTE as f64
    }

    #[inline]
    pub fn bytes(self) -> u64 {
        self.0
    }

    #[inline]
    #[must_use]
    pub fn factor(self, factor: f64) -> ByteSize {
        ByteSize::from_bytes((self.0 as f64 * factor).ceil() as u64)
    }
}

impl TryFrom<i64> for ByteSize {
    type Error = TryFromIntError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Ok(ByteSize(u64::try_from(value)?))
    }
}

#[derive(Copy, Clone, Debug, Ord, PartialOrd, Eq, PartialEq, Deserialize, Serialize, Default)]
#[repr(transparent)]
pub struct ParameterCount(u64);

static PARAMETER_COUNT_REGEXP: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)([BMbm])$").unwrap());

impl FromStr for ParameterCount {
    type Err = ModelRefParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let pcc = PARAMETER_COUNT_REGEXP
            .captures(s)
            .ok_or(ModelRefParseError::InvalidParameterCount())?;
        let number = pcc
            .get(1)
            .ok_or(ModelRefParseError::InvalidParameterCount())?
            .as_str()
            .parse::<u64>()
            .map_err(|_| ModelRefParseError::InvalidParameterCount())?;
        let suffix = pcc
            .get(2)
            .ok_or(ModelRefParseError::InvalidParameterCount())?
            .as_str();
        let multiplier = match suffix.to_uppercase().as_str() {
            "M" => 10u64.pow(6),
            "B" => 10u64.pow(9),
            _ => return Err(ModelRefParseError::InvalidParameterCount()),
        };
        Ok(ParameterCount(number * multiplier))
    }
}

impl TryFrom<i64> for ParameterCount {
    type Error = TryFromIntError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Ok(ParameterCount(u64::try_from(value)?))
    }
}

impl Display for ParameterCount {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub fn calculate_needed_space(parameters: ParameterCount, quant: QuantType) -> ByteSize {
    let fb = parameters.0 as f64 * quant.get_byte_size();
    ByteSize::from_bytes(fb.ceil() as u64)
}

#[derive(Debug, Copy, Clone)]
pub struct ModelSizes {
    pub gpu: ByteSize,
    pub storage: ByteSize,
}

impl ModelSizes {
    pub async fn get(model: &ModelRef) -> Result<ModelSizes, anyhow::Error> {
        let model_information = HfModel::get(model.get_hf_id()).await?;

        Ok(ModelSizes {
            gpu: calculate_needed_space(
                model
                    .param_count
                    .or(model_information.parameter_count)
                    .or(model.param_count_inferred)
                    .ok_or(ModelSizeError::GetParameter())?,
                model.get_quant(),
            ),
            storage: model_information
                .storage_size
                .or_else(|| {
                    Some(calculate_needed_space(
                        match model
                            .param_count
                            .or(model_information.parameter_count)
                            .or(model.param_count_inferred)
                        {
                            Some(params) => params,
                            None => return None,
                        },
                        model.get_quant(),
                    ))
                })
                .ok_or(ModelSizeError::GetStorageSize())?,
        })
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ModelSizeError {
    #[error("missing total safetensors parameter count")]
    GetParameter(),
    #[error("missing storage size")]
    GetStorageSize(),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_ref_valid_parsing() {
        let m: ModelRef = "meta-llama/Llama-2-7b".parse().unwrap();
        assert_eq!(m.org, "meta-llama");
        assert_eq!(m.repo, "Llama-2-7b");
        assert_eq!(m.rev, None);
        assert_eq!(m.path, None);

        let m: ModelRef = "meta-llama/Llama-2-7b:main/model.gguf@G4".parse().unwrap();
        assert_eq!(m.org, "meta-llama");
        assert_eq!(m.repo, "Llama-2-7b");
        assert_eq!(m.rev.as_deref(), Some("main"));
        assert_eq!(m.path.as_deref(), Some("model.gguf"));
        assert_eq!(m.quant, Some(QuantType::Gguf(4)));
    }

    #[test]
    fn test_model_ref_rejects_unsafe_rev() {
        assert!("meta-llama/Llama-2-7b:main;rm -rf /".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:$(id)".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:`id`".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:v1.0)evil".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:v1.0&&evil".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:v1.0|evil".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:v1.0>evil".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:v 1.0".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b:..".parse::<ModelRef>().is_err());
    }

    #[test]
    fn test_model_ref_rejects_unsafe_path() {
        assert!("meta-llama/Llama-2-7b/model.gguf;cat /etc/passwd".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/model.gguf)evil".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/$(whoami)".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/`whoami`".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/model.gguf&&id".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/model.gguf|id".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/model name.gguf".parse::<ModelRef>().is_err());
        assert!("meta-llama/Llama-2-7b/../../etc/passwd".parse::<ModelRef>().is_err());
    }
}
