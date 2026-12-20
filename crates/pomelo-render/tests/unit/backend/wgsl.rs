use super::*;
#[test]
fn all_shared_wgsl_shaders_validate() {
    for shader in ALL {
        validated(shader).unwrap_or_else(|e| panic!("WGSL {shader:?}: {e:#}"));
    }
}

const ALL: [Shader; 10] = [
    Shader::Trace,
    Shader::TraceCoverage,
    Shader::TracePaint,
    Shader::TraceComposite,
    Shader::BoardBlit,
    Shader::Pad,
    Shader::Text,
    Shader::Label,
    Shader::Copper,
    Shader::Probe,
];

fn has_geometry_buffer(shader: Shader) -> bool {
    !matches!(
        shader,
        Shader::Probe | Shader::TraceComposite | Shader::BoardBlit
    )
}

#[test]
fn every_shader_translates_to_metal_with_driver_bindings() {
    for shader in ALL {
        let source = msl(shader).unwrap_or_else(|error| panic!("{shader:?}: {error:#}"));
        assert!(source.contains("[[buffer(0)]]"), "{shader:?}: uniforms");
        if has_geometry_buffer(shader) {
            assert!(source.contains("[[buffer(1)]]"), "{shader:?}: geometry");
        }
        assert!(!source.contains("fake"), "{shader:?}: unresolved binding");
    }
    let label = msl(Shader::Label).unwrap();
    assert!(label.contains("[[texture(0)]]"));
    assert!(label.contains("[[sampler(0)]]"));
    let composite = msl(Shader::TraceComposite).unwrap();
    assert!(composite.contains("[[texture(0)]]"));
    assert!(composite.contains("[[texture(1)]]"));
    let blit = msl(Shader::BoardBlit).unwrap();
    assert!(blit.contains("[[texture(0)]]"));
    assert!(blit.contains("[[texture(1)]]"));
    assert!(blit.contains("[[sampler(0)]]"));
}

#[test]
fn every_shader_translates_to_d3d11_with_driver_bindings() {
    for shader in ALL {
        let source = hlsl(shader).unwrap_or_else(|error| panic!("{shader:?}: {error:#}"));
        assert!(source.text.contains("register(b0)"), "{shader:?}: uniforms");
        if has_geometry_buffer(shader) {
            assert!(
                source.text.contains("ByteAddressBuffer") && source.text.contains("register(t0)"),
                "{shader:?}: geometry"
            );
        }
        assert!(
            !source.text.contains(", space"),
            "{shader:?}: unsupported register space"
        );
        assert!(!source.text.contains("nagaSamplerHeap"));
        assert_eq!(source.vertex, "vertex_main");
        assert_eq!(source.fragment, "fragment_main");
        assert_eq!(source.clear.is_some(), shader == Shader::Copper);
    }
    let label = hlsl(Shader::Label).unwrap();
    assert!(label.text.contains("register(t2)"));
    assert!(label.text.contains("register(s0)"));
    let composite = hlsl(Shader::TraceComposite).unwrap();
    assert!(composite.text.contains("register(t2)"));
    assert!(composite.text.contains("register(t3)"));
    let blit = hlsl(Shader::BoardBlit).unwrap();
    assert!(blit.text.contains("register(t2)"));
    assert!(blit.text.contains("register(t3)"));
    assert!(blit.text.contains("register(s0)"));
}

#[test]
fn d3d11_rejects_unconverted_register_spaces() {
    assert!(bind_d3d11_samplers("Texture2D image : register(t0, space1);\n").is_err());
}

#[test]
fn shader_instance_strides_match_uploaded_cpu_structures() {
    let cases = [
        (Shader::Trace, size_of::<crate::tracks::TraceInstance>()),
        (Shader::Pad, size_of::<crate::pads::PadInstance>()),
        (
            Shader::Text,
            size_of::<crate::text_instances::TextInstance>(),
        ),
        (Shader::Label, size_of::<crate::text::msdf::GlyphInstance>()),
        (Shader::Copper, size_of::<crate::copper::CopperVertex>()),
    ];
    for (shader, expected) in cases {
        let (module, _) = validated(shader).unwrap();
        let (_, geometry) = module
            .global_variables
            .iter()
            .find(|(_, variable)| {
                variable
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.group == 0 && binding.binding == 1)
            })
            .expect("geometry storage binding");
        let naga::TypeInner::Array { stride, .. } = module.types[geometry.ty].inner else {
            panic!("{shader:?}: geometry must be an array");
        };
        assert_eq!(
            stride as usize, expected,
            "{shader:?}: GPU/CPU instance stride"
        );
    }
}

#[test]
fn frame_opacity_follows_the_cpu_uniform_payload() {
    for (shader, payload_bytes) in [
        (Shader::Trace, 128),
        (Shader::TraceCoverage, 128),
        (Shader::TracePaint, 128),
        (Shader::TraceComposite, 80),
        (Shader::BoardBlit, 112),
        (Shader::Pad, 128),
        (Shader::Text, 128),
        (Shader::Label, 128),
        (Shader::Copper, 176),
        (Shader::Probe, 112),
    ] {
        let (module, _) = validated(shader).unwrap();
        let (_, frame) = module
            .global_variables
            .iter()
            .find(|(_, variable)| {
                variable
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.group == 0 && binding.binding == 0)
            })
            .expect("frame uniform binding");
        let naga::TypeInner::Struct { ref members, span } = module.types[frame.ty].inner else {
            panic!("{shader:?}: frame must be a struct");
        };
        let inherited = members
            .iter()
            .find(|m| m.name.as_deref() == Some("inherited"))
            .expect("opacity member");
        let pattern = members.last().expect("pattern member");
        assert_eq!(
            (pattern.name.as_deref(), pattern.offset),
            (Some("material_pattern"), payload_bytes + 16)
        );
        assert_eq!(
            (inherited.name.as_deref(), inherited.offset, span),
            (
                Some("inherited"),
                payload_bytes,
                payload_bytes
                    + size_of::<crate::backend::common::driver::MaterialUniforms>() as u32
            ),
            "{shader:?}: driver appends opacity after the CPU payload"
        );
    }
}

#[test]
fn label_atlas_and_sampler_match_driver_bindings() {
    let (module, _) = validated(Shader::Label).unwrap();
    let mut bindings: Vec<_> = module
        .global_variables
        .iter()
        .filter_map(|(_, variable)| {
            variable
                .binding
                .as_ref()
                .map(|binding| (binding.group, binding.binding))
        })
        .collect();
    bindings.sort_unstable();
    assert_eq!(bindings, [(0, 0), (0, 1), (0, 2), (0, 3)]);
}

#[test]
fn copper_has_separate_indexed_and_clear_vertex_entry_points() {
    let (module, _) = validated(Shader::Copper).unwrap();
    let entry_points: std::collections::BTreeMap<_, _> = module
        .entry_points
        .iter()
        .map(|entry| (entry.name.as_str(), entry.stage))
        .collect();
    assert_eq!(
        entry_points,
        std::collections::BTreeMap::from([
            ("vertex_main", naga::ShaderStage::Vertex),
            ("clear_main", naga::ShaderStage::Vertex),
            ("fragment_main", naga::ShaderStage::Fragment),
        ])
    );
}
