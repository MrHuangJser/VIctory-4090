use super::*;

#[derive(Default)]
struct Kept {
    codes: Vec<Vec<u8>>,
    lost: Vec<String>,
}

impl Keep for Kept {
    fn root(&mut self, root: *mut c_void) -> u32 {
        root as usize as u32
    }
    fn code(&mut self, code: &[u8]) -> u32 {
        self.codes.push(code.to_vec());
        self.codes.len() as u32 - 1
    }
    fn lost(&mut self, what: &str) {
        self.lost.push(what.into());
    }
}

#[test]
fn a_stream_is_taken_apart() {
    #[repr(C, align(8))]
    struct Sub<T>(i32, T);
    #[repr(C)]
    struct Stream {
        root: Sub<usize>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        unknown: Sub<u32>,
    }
    let bytes = [1u8, 2, 3];
    let mut s = Stream {
        root: Sub(0, 77),
        ms: Sub(
            25,
            D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: 3,
            },
        ),
        blend: Sub(8, D3D12_BLEND_DESC::default()),
        mask: Sub(9, 5),
        raster: Sub(
            10,
            D3D12_RASTERIZER_DESC {
                DepthBias: 6,
                ..Default::default()
            },
        ),
        depth: Sub(11, D3D12_DEPTH_STENCIL_DESC::default()),
        targets: Sub(
            15,
            D3D12_RT_FORMAT_ARRAY {
                NumRenderTargets: 3,
                ..Default::default()
            },
        ),
        dsv: Sub(16, DXGI_FORMAT(40)),
        samples: Sub(
            17,
            DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        ),
        unknown: Sub(99, 0),
    };
    let d = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<Stream>(),
        pPipelineStateSubobjectStream: (&raw mut s).cast(),
    };
    let mut kept = Kept::default();
    // SAFETY: the stream above.
    let parts = unsafe { stream(&d, &mut kept) };
    assert_eq!(kept.codes, [vec![1, 2, 3]]);
    assert_eq!(kept.lost.len(), 1, "the unknown subobject is reported");
    assert_eq!(parts.len(), 9);
    assert_eq!(parts[0], Part::Root { root: 77 });
    assert_eq!(parts[1], Part::Code { kind: 25, blob: 0 });
    assert_eq!(
        parts[3],
        Part::Plain {
            kind: 9,
            data: Blob(5u32.to_le_bytes().to_vec())
        }
    );
    let Part::Plain { kind: 10, data } = &parts[4] else {
        panic!("{:?}", parts[4])
    };
    assert_eq!(data.0.len(), size_of::<D3D12_RASTERIZER_DESC>());
    assert_eq!(
        parts[7],
        Part::Plain {
            kind: 16,
            data: Blob(40u32.to_le_bytes().to_vec())
        }
    );
}

#[test]
fn a_truncated_stream_subobject_is_lost() {
    #[repr(C, align(8))]
    struct Sub<T>(i32, T);
    let mut s = Sub(9, 5u32);
    let d = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: 4,
        pPipelineStateSubobjectStream: (&raw mut s).cast(),
    };
    let mut kept = Kept::default();
    // SAFETY: the allocation holds the payload, but the declared stream
    // ends after the subobject's kind.
    let parts = unsafe { stream(&d, &mut kept) };
    assert!(parts.is_empty());
    assert_eq!(
        kept.lost,
        ["a truncated pipeline stream's subobject of type 9, and those after it"]
    );
}

#[test]
fn a_complete_unpadded_final_subobject_is_taken() {
    #[repr(C, align(8))]
    struct Sub<T>(i32, T);
    let mut s = Sub(
        17,
        DXGI_SAMPLE_DESC {
            Count: 4,
            Quality: 7,
        },
    );
    let d = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: 12,
        pPipelineStateSubobjectStream: (&raw mut s).cast(),
    };
    let mut kept = Kept::default();
    // SAFETY: the declared stream covers the kind and complete payload,
    // but not the allocation's trailing alignment padding.
    let parts = unsafe { stream(&d, &mut kept) };
    assert_eq!(
        parts,
        [Part::Plain {
            kind: 17,
            data: Blob([4u32.to_le_bytes(), 7u32.to_le_bytes()].concat()),
        }]
    );
    assert!(kept.lost.is_empty());
}

#[test]
fn stream_subobject_bounds_reject_truncation_and_overflow() {
    assert_eq!(subobject_bounds(0, 4, 4, 8), Some((4, 8)));
    assert_eq!(subobject_bounds(0, 4, 8, 12), Some((4, 16)));
    assert_eq!(subobject_bounds(0, 4, 4, 7), None);
    assert_eq!(
        subobject_bounds(usize::MAX - 3, 8, 16, usize::MAX),
        None
    );
    assert_eq!(
        subobject_bounds(0, usize::MAX - 3, 16, usize::MAX),
        None
    );
    assert_eq!(
        subobject_bounds(usize::MAX - 14, 0, 8, usize::MAX),
        None
    );
}
