use std::fs::{File, canonicalize};
use std::io::{self, BufReader};
use std::path::Path;
use std::thread;

use ort::memory::Allocator;
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, ValueType};
use serde::Deserialize;
use tokenizers::Tokenizer;

use super::features::{FEATURE_COUNT, FRAME_COUNT, Features, STRIDE_SAMPLES, WINDOW_SAMPLES};
use super::transcript;

pub(super) const ENCODER: &str = "onnx/encoder_model_quantized.onnx";
pub(super) const DECODER: &str = "onnx/decoder_model_merged_quantized.onnx";

/// Owns the CPU sessions and tokenizer for one isolated Whisper operation.
pub(super) struct Whisper {
    encoder: Session,
    decoder: Session,
    cache: Vec<CacheTensor>,
    tokenizer: Tokenizer,
    prompt: Generation,
}

#[derive(Deserialize)]
struct Generation {
    decoder_start_token_id: i64,
    eos_token_id: u32,
    no_timestamps_token_id: u32,
    lang_to_id: std::collections::BTreeMap<String, i64>,
    task_to_id: std::collections::BTreeMap<String, i64>,
    begin_suppress_tokens: Vec<u32>,
    max_length: usize,
}

struct CacheTensor {
    input: String,
    output: String,
    empty_shape: [i64; 4],
    persists_after_first_step: bool,
}

impl Whisper {
    /// Loads the same CPU weights and tokenizer as the legacy desktop worker.
    pub fn load(directory: &Path, library: &Path) -> io::Result<Self> {
        let environment = ort::init_from(canonicalize(library)?)
            .map_err(io::Error::other)?
            .with_telemetry(false)
            .with_execution_providers([ort::ep::CPU::default().build()])
            .build()
            .map_err(io::Error::other)?;
        let load = |name| {
            let threads = thread::available_parallelism().map_or(1, |value| value.get().min(4));
            let mut builder = Session::builder(&environment)
                .map_err(io::Error::other)?
                .with_intra_threads(threads)
                .map_err(session_error)?
                .with_inter_threads(1)
                .map_err(session_error)?;
            // Windows ONNX Runtime needs the verbatim path when a profile exceeds MAX_PATH.
            builder
                .commit_from_file(canonicalize(directory.join(name))?)
                .map_err(io::Error::other)
        };
        let encoder = load(ENCODER)?;
        let decoder = load(DECODER)?;
        let cache = decoder
            .inputs()
            .iter()
            .filter_map(|input| {
                let suffix = input.name().strip_prefix("past_key_values.")?;
                Some(CacheTensor::from_metadata(suffix, input.dtype()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        if cache.is_empty()
            || cache.iter().any(|entry| {
                !decoder
                    .outputs()
                    .iter()
                    .any(|output| output.name() == entry.output)
            })
        {
            return Err(invalid_model());
        }
        let tokenizer =
            Tokenizer::from_file(directory.join("tokenizer.json")).map_err(io::Error::other)?;
        let prompt = serde_json::from_reader(BufReader::new(File::open(
            directory.join("generation_config.json"),
        )?))?;
        Ok(Self {
            encoder,
            decoder,
            cache,
            tokenizer,
            prompt,
        })
    }

    /// Transcribes bounded PCM in overlapping windows and decodes the merged sequence.
    pub fn transcribe(&mut self, pcm: &[u8], language: &str) -> io::Result<String> {
        let samples: Vec<_> = pcm
            .chunks_exact(2)
            .map(|pair| f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0)
            .collect();
        let features = Features::new();
        let mut excerpts = Vec::new();
        for start in (0..samples.len()).step_by(WINDOW_SAMPLES - 2 * STRIDE_SAMPLES) {
            let end = (start + WINDOW_SAMPLES).min(samples.len());
            let excerpt = features.extract(&samples[start..end]);
            excerpts.push(self.generate(excerpt, language)?);
            if end == samples.len() {
                break;
            }
        }
        let tokens = transcript::merge(excerpts);
        let text = self
            .tokenizer
            .decode(&tokens, true)
            .map_err(io::Error::other)?;
        Ok(cleanup(text))
    }

    /// Encodes one window and uses cached attention state during greedy decoding.
    fn generate(&mut self, features: Vec<f32>, language: &str) -> io::Result<Vec<u32>> {
        let features = Tensor::from_array(([1, FEATURE_COUNT, FRAME_COUNT], features))
            .map_err(io::Error::other)?;
        let mut encoded = self
            .encoder
            .run(ort::inputs!["input_features" => features])
            .map_err(io::Error::other)?;
        let hidden = encoded
            .remove("last_hidden_state")
            .ok_or_else(invalid_model)?;
        let mut decoder_input = self.prompt.prefix(language)?;
        let max_tokens = self
            .prompt
            .max_length
            .min(448)
            .saturating_sub(decoder_input.len());
        let allocator = Allocator::default();
        let mut cache = self
            .cache
            .iter()
            .map(|entry| {
                Tensor::<f32>::new(&allocator, entry.empty_shape)
                    .map(Tensor::into_dyn)
                    .map_err(io::Error::other)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut tokens = Vec::new();
        for step in 0..max_tokens {
            let use_cache = step != 0;
            let ids = Tensor::from_array(([1, decoder_input.len()], decoder_input))
                .map_err(io::Error::other)?;
            let branch = Tensor::from_array(([1], vec![use_cache])).map_err(io::Error::other)?;
            let mut inputs: Vec<(String, SessionInputValue<'_>)> = vec![
                ("input_ids".into(), ids.into()),
                ("encoder_hidden_states".into(), (&hidden).into()),
                ("use_cache_branch".into(), branch.into()),
            ];
            inputs.extend(
                self.cache
                    .iter()
                    .zip(&cache)
                    .map(|(entry, value)| (entry.input.clone(), value.into())),
            );
            let mut result = self.decoder.run(inputs).map_err(io::Error::other)?;
            let token = self
                .prompt
                .next_token(result.get("logits").ok_or_else(invalid_model)?, use_cache)?;
            if token == self.prompt.eos_token_id {
                break;
            }
            if token < self.prompt.no_timestamps_token_id {
                tokens.push(token);
            }
            // The merged decoder returns empty cross-attention caches on subsequent steps.
            for (entry, value) in self.cache.iter().zip(&mut cache) {
                if !use_cache || !entry.persists_after_first_step {
                    *value = result.remove(&entry.output).ok_or_else(invalid_model)?;
                }
            }
            decoder_input = vec![i64::from(token)];
        }
        Ok(tokens)
    }
}

impl CacheTensor {
    /// Derives the empty initial cache geometry from the pinned decoder's input metadata.
    fn from_metadata(suffix: &str, value: &ValueType) -> io::Result<Self> {
        let ValueType::Tensor { shape, .. } = value else {
            return Err(invalid_model());
        };
        let [_, heads, _, width] = **shape else {
            return Err(invalid_model());
        };
        if !(1..=64).contains(&heads) || !(1..=256).contains(&width) {
            return Err(invalid_model());
        }
        Ok(Self {
            input: format!("past_key_values.{suffix}"),
            output: format!("present.{suffix}"),
            empty_shape: [1, heads, 0, width],
            persists_after_first_step: suffix.contains(".encoder."),
        })
    }
}

impl Generation {
    /// Reproduces the legacy transcription prompt, including its English default.
    fn prefix(&self, language: &str) -> io::Result<Vec<i64>> {
        let code = if language == "auto" { "en" } else { language };
        let language = self
            .lang_to_id
            .get(&format!("<|{code}|>"))
            .ok_or_else(invalid_model)?;
        let task = self
            .task_to_id
            .get("transcribe")
            .ok_or_else(invalid_model)?;
        Ok(vec![
            self.decoder_start_token_id,
            *language,
            *task,
            i64::from(self.no_timestamps_token_id),
        ])
    }

    /// Chooses the highest finite logit from the last decoder position.
    fn next_token(&self, logits: &DynValue, use_cache: bool) -> io::Result<u32> {
        let (shape, scores) = logits
            .try_extract_tensor::<f32>()
            .map_err(io::Error::other)?;
        let vocabulary = shape
            .last()
            .and_then(|value| usize::try_from(*value).ok())
            .filter(|value| (1..=scores.len()).contains(value))
            .ok_or_else(invalid_model)?;
        let mut best = (f32::NEG_INFINITY, None);
        for (index, &score) in scores[scores.len() - vocabulary..].iter().enumerate() {
            let token = index as u32;
            if score.is_finite()
                && score > best.0
                && (use_cache || !self.begin_suppress_tokens.contains(&token))
            {
                best = (score, Some(token));
            }
        }
        best.1.ok_or_else(invalid_model)
    }
}

/// Cleans common tokenization spaces while retaining the transcript's leading whitespace.
fn cleanup(mut text: String) -> String {
    for (from, to) in [
        (" .", "."),
        (" ?", "?"),
        (" !", "!"),
        (" ,", ","),
        (" ' ", "'"),
        (" n't", "n't"),
        (" 'm", "'m"),
        (" 's", "'s"),
        (" 've", "'ve"),
        (" 're", "'re"),
    ] {
        text = text.replace(from, to);
    }
    text
}

/// Describes incompatible files without including audio or model tensor values in errors.
fn invalid_model() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The installed Whisper model is incompatible.",
    )
}

/// Keeps the runtime error text without moving its thread-local session builder into an error.
fn session_error(error: ort::Error<ort::session::builder::SessionBuilder>) -> io::Error {
    io::Error::other(error.to_string())
}
