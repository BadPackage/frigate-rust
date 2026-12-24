use std::path::Path;

use ort::environment::Environment;
use ort::session::{Session, SessionInputs};
use ort::value::{DynValue, TensorElementType};

use super::protocol::TensorSpec;
use super::store::{LoadedSession, SessionBackend};
use super::tensor::{
    NativeInput, NativeOutput, bytes_to_ort_tensor, ort_value_to_bytes, outlet_meta,
};
use crate::config::ProviderOptions;
use crate::engine::load_enrichment_session;
use crate::tensor::{from_f32, from_i64, input_type, to_f32};

pub(super) struct OrtBackend {
    pub(super) env: Environment,
    pub(super) options: ProviderOptions,
}

impl SessionBackend<Session> for OrtBackend {
    fn load(
        &self,
        path: &Path,
        device: &str,
        model_type: &str,
    ) -> Result<LoadedSession<Session>, String> {
        let loaded = load_enrichment_session(&self.env, path, device, model_type, &self.options)?;
        let inputs = loaded.session.inputs().iter().map(outlet_meta).collect();
        let outputs = loaded.session.outputs().iter().map(outlet_meta).collect();

        Ok(LoadedSession {
            session: loaded.session,
            device: loaded.device.to_string(),
            inputs,
            outputs,
        })
    }

    fn run(
        &self,
        session: &mut Session,
        inputs: &[TensorSpec],
        payload: &[u8],
    ) -> Result<(Vec<TensorSpec>, Vec<u8>), String> {
        let mut offset = 0usize;
        let mut ort_inputs: Vec<(String, DynValue)> = Vec::with_capacity(inputs.len());

        for spec in inputs {
            let end = offset
                .checked_add(spec.bytes)
                .ok_or_else(|| "input payload offset overflowed".to_string())?;
            let raw = payload.get(offset..end).ok_or_else(|| {
                format!(
                    "input {:?} requires bytes {offset}..{end}, payload has {} bytes",
                    spec.name,
                    payload.len()
                )
            })?;
            offset = end;

            let tensor = bytes_to_ort_tensor(spec, raw)?;
            ort_inputs.push((spec.name.clone(), tensor));
        }

        let outputs = session
            .run(SessionInputs::from(ort_inputs))
            .map_err(|e| format!("inference failed: {e}"))?;

        let mut out_specs = Vec::with_capacity(outputs.len());
        let mut out_payload = Vec::new();
        for (name, value) in outputs.iter() {
            out_specs.push(ort_value_to_bytes(name, &value, &mut out_payload)?);
        }

        Ok((out_specs, out_payload))
    }

    fn run_native(
        &self,
        session: &mut Session,
        inputs: Vec<NativeInput>,
    ) -> Result<Vec<NativeOutput>, String> {
        let mut ort_inputs: Vec<(String, DynValue)> = Vec::with_capacity(inputs.len());

        for input in inputs {
            let (name, tensor) = match input {
                NativeInput::F32 { name, shape, data } => {
                    let ty = input_type(session, &name).unwrap_or(TensorElementType::Float32);
                    (name, from_f32(ty, shape, data)?)
                }
                NativeInput::I64 { name, shape, data } => {
                    let ty = input_type(session, &name).unwrap_or(TensorElementType::Int64);
                    (name, from_i64(ty, shape, data)?)
                }
            };
            ort_inputs.push((name, tensor));
        }

        let outputs = session
            .run(SessionInputs::from(ort_inputs))
            .map_err(|e| format!("inference failed: {e}"))?;

        outputs
            .iter()
            .map(|(name, value)| {
                let (shape, data) = to_f32(&value).map_err(|e| format!("{name}: {e}"))?;
                Ok(NativeOutput {
                    name: name.to_string(),
                    shape,
                    data,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tensor::tests::{HALF_MODEL, no_runtime};

    /// Needs ONNX Runtime: skipped unless `ORT_DYLIB_PATH` points to it.
    #[test]
    fn half_precision_enrichment_models_run() {
        if no_runtime() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("frigate-enrich-f16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("model.onnx");
        std::fs::write(&path, HALF_MODEL).unwrap();
        let backend = OrtBackend {
            env: crate::engine::init_runtime().unwrap(),
            options: ProviderOptions {
                cache_dir: dir.clone(),
                tensorrt_fp16: false,
                migraphx_library: None,
            },
        };
        let mut loaded = backend.load(&path, "CPU", "face").unwrap();
        assert_eq!(loaded.inputs[0].dtype, "f16");
        let input = NativeInput::F32 {
            name: "x".to_string(),
            shape: vec![1, 3, 2, 2],
            data: (0..12).map(|v| v as f32 / 4.0).collect(),
        };
        let outputs = backend.run_native(&mut loaded.session, vec![input]);
        let output = &outputs.unwrap()[0];
        assert_eq!(output.shape, [1, 3, 2, 2]);
        assert_eq!(output.data[..4], [0.0, 0.5, 1.0, 1.5]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
