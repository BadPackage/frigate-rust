//! Converts between the f32 values the pipelines work with and whatever number
//! format a model declares for its inputs and outputs.

use half::slice::HalfFloatSliceExt;
use half::{bf16, f16};
use ort::session::Session;
use ort::value::{
    DynValue, PrimitiveTensorElementType, Tensor, TensorElementType as Ty, ValueType,
};

pub fn input_type(session: &Session, name: &str) -> Option<Ty> {
    let input = session.inputs().iter().find(|i| i.name() == name)?;
    match input.dtype() {
        ValueType::Tensor { ty, .. } => Some(*ty),
        _ => None,
    }
}

fn tensor<T: PrimitiveTensorElementType + Clone + std::fmt::Debug + 'static>(
    shape: Vec<usize>,
    data: Vec<T>,
) -> Result<DynValue, String> {
    Tensor::from_array((shape, data))
        .map(Tensor::into_dyn)
        .map_err(|e| e.to_string())
}

pub fn from_f32(ty: Ty, shape: Vec<usize>, data: Vec<f32>) -> Result<DynValue, String> {
    match ty {
        Ty::Float32 => tensor(shape, data),
        Ty::Float16 => {
            let mut half = vec![f16::ZERO; data.len()];
            half.convert_from_f32_slice(&data);
            tensor(shape, half)
        }
        Ty::Bfloat16 => {
            let mut half = vec![bf16::ZERO; data.len()];
            half.convert_from_f32_slice(&data);
            tensor(shape, half)
        }
        Ty::Float64 => tensor(shape, data.into_iter().map(f64::from).collect()),
        other => Err(format!(
            "the model wants {other} input, which can't be made"
        )),
    }
}

/// `data` holds pixel values from 0 to 255.
pub fn from_u8(ty: Ty, shape: Vec<usize>, data: Vec<u8>) -> Result<DynValue, String> {
    match ty {
        Ty::Uint8 => tensor(shape, data),
        _ => from_f32(ty, shape, data.into_iter().map(f32::from).collect()),
    }
}

pub fn from_i64(ty: Ty, shape: Vec<usize>, data: Vec<i64>) -> Result<DynValue, String> {
    match ty {
        Ty::Int32 => tensor(shape, data.into_iter().map(|v| v as i32).collect()),
        Ty::Bool => tensor(shape, data.into_iter().map(|v| v != 0).collect()),
        _ => tensor(shape, data),
    }
}

pub fn to_f32(value: &DynValue) -> Result<(Vec<usize>, Vec<f32>), String> {
    let ValueType::Tensor { ty, .. } = value.dtype() else {
        return Err(format!("unsupported model output {:?}", value.dtype()));
    };

    fn read<T: PrimitiveTensorElementType>(
        value: &DynValue,
        convert: impl FnOnce(&[T]) -> Vec<f32>,
    ) -> Result<(Vec<usize>, Vec<f32>), String> {
        let (shape, data) = value.try_extract_tensor::<T>().map_err(|e| e.to_string())?;
        let shape = shape.iter().map(|&d| d.max(0) as usize).collect();
        Ok((shape, convert(data)))
    }
    macro_rules! cast {
        ($ty:ty) => {
            read::<$ty>(value, |data| data.iter().map(|&v| v as f32).collect())
        };
    }

    match ty {
        Ty::Float32 => read::<f32>(value, <[f32]>::to_vec),
        Ty::Float16 => read::<f16>(value, HalfFloatSliceExt::to_f32_vec),
        Ty::Bfloat16 => read::<bf16>(value, HalfFloatSliceExt::to_f32_vec),
        Ty::Float64 => cast!(f64),
        Ty::Int64 => cast!(i64),
        Ty::Int32 => cast!(i32),
        Ty::Int16 => cast!(i16),
        Ty::Int8 => cast!(i8),
        Ty::Uint64 => cast!(u64),
        Ty::Uint32 => cast!(u32),
        Ty::Uint16 => cast!(u16),
        Ty::Uint8 => cast!(u8),
        Ty::Bool => read::<bool>(value, |data| {
            data.iter().map(|&v| f32::from(u8::from(v))).collect()
        }),
        other => Err(format!("unsupported model output type {other}")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// y = x + x, both float16 [1, 3, 2, 2]
    pub const HALF_MODEL: &[u8] = b"\x08\x08\x3a\x4d\x0a\x0e\x0a\x01\x78\x0a\x01\x78\x12\x01\x79\x22\x03\x41\x64\x64\x12\x01\x67\x5a\x1b\x0a\x01\x78\x12\x16\x0a\x14\x08\x0a\x12\x10\x0a\x02\x08\x01\x0a\x02\x08\x03\x0a\x02\x08\x02\x0a\x02\x08\x02\x62\x1b\x0a\x01\x79\x12\x16\x0a\x14\x08\x0a\x12\x10\x0a\x02\x08\x01\x0a\x02\x08\x03\x0a\x02\x08\x02\x0a\x02\x08\x02\x42\x04\x0a\x00\x10\x11";

    pub fn no_runtime() -> bool {
        let missing = std::env::var_os("ORT_DYLIB_PATH").is_none();
        if missing {
            eprintln!("skipped: ORT_DYLIB_PATH is not set");
        }
        missing
    }

    /// Needs ONNX Runtime: skipped unless `ORT_DYLIB_PATH` points to it.
    #[test]
    fn values_survive_every_format_a_model_can_ask_for() {
        if no_runtime() {
            return;
        }
        let _env = crate::engine::init_runtime().unwrap();
        let shape = vec![2, 2];
        let values = vec![-1.5, 0.0, 0.25, 96.0];
        for ty in [Ty::Float16, Ty::Bfloat16, Ty::Float32, Ty::Float64] {
            let made = from_f32(ty, shape.clone(), values.clone()).unwrap();
            assert!(matches!(made.dtype(), ValueType::Tensor { ty: t, .. } if *t == ty));
            assert_eq!(to_f32(&made).unwrap(), (shape.clone(), values.clone()));
            let pixels = from_u8(ty, vec![2], vec![0, 255]).unwrap();
            assert_eq!(to_f32(&pixels).unwrap().1, [0.0, 255.0]);
        }
        let pixels = from_u8(Ty::Uint8, vec![2], vec![0, 255]).unwrap();
        assert_eq!(to_f32(&pixels).unwrap().1, [0.0, 255.0]);
        for ty in [Ty::Int32, Ty::Int64] {
            let ids = from_i64(ty, vec![2], vec![7, 49_407]).unwrap();
            assert_eq!(to_f32(&ids).unwrap().1, [7.0, 49_407.0]);
        }
        assert!(from_f32(Ty::Int8, shape, values).is_err());
    }
}
