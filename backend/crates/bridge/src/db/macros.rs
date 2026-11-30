//! Storage macros shared by the DB schema modules.

/// Implements a serde JSON `ValueCodec` for a schema's value type.
macro_rules! impl_json_value_codec {
    ($schema:ty, $value:ty) => {
        impl ::typed_sled::codec::ValueCodec<$schema> for $value {
            type Decoded = Self;

            fn encode_value(&self) -> Result<Vec<u8>, ::typed_sled::codec::CodecError> {
                ::serde_json::to_vec(self).map_err(|e| {
                    ::typed_sled::codec::CodecError::SerializationFailed {
                        schema: <$schema>::TREE_NAME.0,
                        source: e.into(),
                    }
                })
            }

            fn decode_value(
                data: ::sled::IVec,
            ) -> Result<Self::Decoded, ::typed_sled::codec::CodecError> {
                ::serde_json::from_slice(data.as_ref()).map_err(|e| {
                    ::typed_sled::codec::CodecError::DeserializationFailed {
                        schema: <$schema>::TREE_NAME.0,
                        source: e.into(),
                    }
                })
            }
        }
    };
}

pub(crate) use impl_json_value_codec;
