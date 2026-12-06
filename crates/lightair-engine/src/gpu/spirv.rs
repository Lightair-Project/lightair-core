//! The two shaders of Android's zero-copy camera import: lightair-render's (`ycbcr_spirv`), which
//! builds them as SPIR-V for its import of every `AHardwareBuffer`.

#[cfg(not(target_os = "ios"))]
pub use lightair_render::ycbcr_spirv::{fragment, transform, vertex};

#[cfg(test)]
mod tests {
    use super::*;

    fn parses(words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let module = naga::front::spv::parse_u8_slice(&bytes, &Default::default()).expect("valid SPIR-V");
        naga::valid::Validator::new(Default::default(), naga::valid::Capabilities::all())
            .validate(&module)
            .expect("a valid module");
    }

    #[test]
    fn both_shaders_are_valid_spirv() {
        parses(&vertex());
        // naga reads no combined image-sampler variables (what GLSL's `sampler2D` is, and what a
        // Y′CbCr conversion needs): the fragment shader is checked as a module only
        let mut l = rspirv::dr::Loader::new();
        rspirv::binary::parse_words(fragment(), &mut l).expect("a SPIR-V module");
        let m = l.module();
        assert_eq!(m.entry_points.len(), 1);
        assert!(m.types_global_values.iter().any(|i| i.class.opcode == rspirv::spirv::Op::TypeSampledImage));
    }

    #[test]
    fn the_transform_matches_the_yuv_shaders() {
        let at = |t: [f32; 8], x: f32, y: f32| (t[0] * x + t[1] * y + t[4], t[2] * x + t[3] * y + t[5]);
        // upright top-left comes from…
        assert_eq!(at(transform(0, false), 0.0, 0.0), (0.0, 0.0));
        assert_eq!(at(transform(90, false), 0.0, 0.0), (0.0, 1.0));
        assert_eq!(at(transform(180, false), 0.0, 0.0), (1.0, 1.0));
        assert_eq!(at(transform(270, false), 0.0, 0.0), (1.0, 0.0));
        // mirrored: x flipped before turning
        assert_eq!(at(transform(0, true), 0.0, 0.0), (1.0, 0.0));
        assert_eq!(at(transform(90, true), 0.0, 0.0), (0.0, 0.0));
        assert_eq!(at(transform(90, true), 1.0, 0.0), (0.0, 1.0));
    }
}
