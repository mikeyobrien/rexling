mod activity;
mod progress;
mod engine;
mod updates;
mod uploads;
mod forwards;
mod mirror;
use engine::Session;
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{jlong, jstring, jbyteArray},
};
use std::{
    collections::HashMap,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

static SESSIONS: OnceLock<Mutex<HashMap<u64, Session>>> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);
fn sessions() -> &'static Mutex<HashMap<u64, Session>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn string(env: &mut JNIEnv, value: String) -> jstring {
    env.new_string(value)
        .map(JString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_create(
    mut env: JNIEnv,
    _class: JClass,
) -> jlong {
    let result = std::panic::catch_unwind(|| -> anyhow::Result<u64> {
        let session = Session::spawn()?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        sessions()
            .lock()
            .map_err(|_| anyhow::anyhow!("session registry unavailable"))?
            .insert(id, session);
        Ok(id)
    });
    match result {
        Ok(Ok(id)) => id as jlong,
        _ => {
            let _ = env.throw_new(
                "java/lang/IllegalStateException",
                "Could not start terminal worker",
            );
            0
        }
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_command(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    request: JString,
) -> jstring {
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<()> {
            let request: String = env.get_string(&request)?.into();
            let value = serde_json::from_str(&request)?;
            let sessions = sessions()
                .lock()
                .map_err(|_| anyhow::anyhow!("session registry unavailable"))?;
            sessions
                .get(&(handle as u64))
                .ok_or_else(|| anyhow::anyhow!("terminal session is closed"))?
                .command(value)
        }));
    let message = match result {
        Ok(Ok(())) => String::new(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "Native command failed".into(),
    };
    string(&mut env, message)
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_poll(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    after: jlong,
) -> jstring {
    let result = std::panic::catch_unwind(|| -> anyhow::Result<String> {
        let sessions = sessions()
            .lock()
            .map_err(|_| anyhow::anyhow!("session registry unavailable"))?;
        sessions
            .get(&(handle as u64))
            .ok_or_else(|| anyhow::anyhow!("terminal session is closed"))?
            .poll(after.max(0) as u64)
    });
    string(
        &mut env,
        match result {
            Ok(Ok(value)) => value,
            _ => String::new(),
        },
    )
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_destroy(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    let _ = std::panic::catch_unwind(|| {
        if let Ok(mut sessions) = sessions().lock() {
            sessions.remove(&(handle as u64));
        }
        if let Some(Ok(mut transfers)) = TRANSFERS.get().map(Mutex::lock) {
            transfers.remove(&(handle as u64));
        }
    });
}

/// Wait without holding the handle registry lock. Destroy wakes pending readers.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_awaitUpdate(
    _env: JNIEnv, _class: JClass, handle: jlong, after: jlong, timeout_ms: jlong,
) -> jlong {
    std::panic::catch_unwind(|| {
        let notifier=sessions().lock().ok().and_then(|s|s.get(&(handle as u64)).map(|s|s.updates.clone()));
        notifier.map_or(-1,|n|n.wait(after.max(0) as u64,timeout_ms.clamp(1,1000) as u64))
    }).unwrap_or(-1)
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_readUpdate(
    mut env: JNIEnv, _class: JClass, handle: jlong, after: jlong,
) -> jbyteArray {
    let result=std::panic::catch_unwind(|| -> anyhow::Result<Vec<u8>> {
        let shared=sessions().lock().map_err(|_|anyhow::anyhow!("registry unavailable"))?
            .get(&(handle as u64)).map(|s|s.shared.clone()).ok_or_else(||anyhow::anyhow!("closed"))?;
        let mut state=shared.lock().map_err(|_|anyhow::anyhow!("state unavailable"))?;
        Ok(updates::encode(&mut state,after.max(0) as u64))
    });
    match result {Ok(Ok(bytes))=>env.byte_array_from_slice(&bytes).map(|a|a.into_raw()).unwrap_or(std::ptr::null_mut()),
        _=>{let _=env.throw_new("java/lang/IllegalStateException","Native update failed");std::ptr::null_mut()}}
}

/// Overflow packets waiting for the caller to grow its direct buffer and retry, by handle.
static TRANSFERS: OnceLock<Mutex<HashMap<u64, Vec<u8>>>> = OnceLock::new();
/// Encode the next update directly into a direct buffer the caller owns and reuses, so a video
/// frame allocates nothing on the Java heap or an intermediate native Vec on the fast path. Returns
/// the packet's length, 0 when there is none, or the negated length when the buffer is too small.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_readUpdateInto(
    mut env: JNIEnv, _class: JClass, handle: jlong, after: jlong, buffer: jni::objects::JByteBuffer,
) -> jni::sys::jint {
    let target=env.get_direct_buffer_address(&buffer).ok().zip(env.get_direct_buffer_capacity(&buffer).ok());
    let result=std::panic::catch_unwind(|| -> anyhow::Result<i32> {
        let (address,capacity)=target.ok_or_else(||anyhow::anyhow!("not a direct buffer"))?;
        let shared=sessions().lock().map_err(|_|anyhow::anyhow!("registry unavailable"))?
            .get(&(handle as u64)).map(|s|s.shared.clone()).ok_or_else(||anyhow::anyhow!("closed"))?;
        let mut transfers=TRANSFERS.get_or_init(||Mutex::new(HashMap::new())).lock().map_err(|_|anyhow::anyhow!("transfer unavailable"))?;
        if let Some(packet)=transfers.remove(&(handle as u64)) {
            let length=i32::try_from(packet.len())?;
            if packet.len()>capacity {
                transfers.insert(handle as u64,packet);
                return Ok(-length);
            }
            // The caller owns `capacity` bytes at `address` for the duration of this call.
            unsafe {std::ptr::copy_nonoverlapping(packet.as_ptr(),address,packet.len());}
            return Ok(length);
        }
        let mut state=shared.lock().map_err(|_|anyhow::anyhow!("state unavailable"))?;
        let slice=unsafe {std::slice::from_raw_parts_mut(address,capacity)};
        match updates::encode_into_slice(&mut state,after.max(0) as u64,slice) {
            updates::DirectEncode::Empty=>Ok(0),
            updates::DirectEncode::Written(len)=>Ok(i32::try_from(len)?),
            updates::DirectEncode::Overflow(packet)=>{
                let length=i32::try_from(packet.len())?;
                transfers.insert(handle as u64,packet);
                Ok(-length)
            }
        }
    });
    match result {Ok(Ok(length))=>length,
        _=>{let _=env.throw_new("java/lang/IllegalStateException","Native update failed");0}}
}

/// Turns straight-alpha RGBA into the premultiplied RGBA an Android bitmap stores, in a single pass.
/// Returns whether every pixel was opaque, in which case nothing changed. Rounds as Skia does,
/// so a picture looks the same as one Android premultiplied itself.
fn premultiply(pixels: &mut [u8]) -> bool {
    // Rounded corners often make an entire surface non-opaque even though
    // most cache lines are solid. Reduce packed pixels before writing a block.
    fn convert(block: &mut [[u8; 4]]) {
        for pixel in block {
            // Red and blue occupy independent 16-bit lanes. Each sum
            // is at most 65153 + 254; the mask prevents cross-lane carry.
            let rgba = u32::from_le_bytes(*pixel);
            let alpha = rgba >> 24;
            let rb = (rgba & 0x00ff00ff) * alpha + 0x00800080;
            let rb = ((rb + ((rb >> 8) & 0x00ff00ff)) >> 8) & 0x00ff00ff;
            let g = ((rgba >> 8) & 255) * alpha + 128;
            let g = (g + (g >> 8)) & 0xff00;
            *pixel = (rb | g | (alpha << 24)).to_le_bytes();
        }
    }
    let (blocks, tail) = pixels.as_chunks_mut::<4>().0.as_chunks_mut::<32>();
    let mut opaque = true;
    for block in blocks {
        let bits = block.iter().fold(u32::MAX, |bits, &p| bits & u32::from_le_bytes(p));
        if bits >> 24 != 255 {
            opaque = false;
            convert(block);
        }
    }
    if tail.iter().any(|p| p[3] != 255) {
        opaque = false;
        convert(tail);
    }
    opaque
}

/// Readies a stretch of RGBA in a direct buffer to be copied into a bitmap as it is: 1 when
/// every pixel is opaque, 0 when see-through pixels were premultiplied in place, -1 when the
/// buffer could not be used and is untouched. A web page with rounded or see-through parts is
/// millions of pixels per frame; converting them one by one in Kotlin took over 100 ms.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_premultiplyPixels(
    env: JNIEnv, _class: JClass, buffer: jni::objects::JByteBuffer, offset: jni::sys::jint, length: jni::sys::jint,
) -> jni::sys::jint {
    let target=env.get_direct_buffer_address(&buffer).ok().zip(env.get_direct_buffer_capacity(&buffer).ok());
    target.and_then(|(address,capacity)| {
        let (offset,length)=(usize::try_from(offset).ok()?,usize::try_from(length).ok()?);
        if offset.checked_add(length).is_none_or(|end|end>capacity) {return None;}
        // The caller owns the buffer for the duration of this call, and the range is inside it.
        let pixels=unsafe {std::slice::from_raw_parts_mut(address.add(offset),length)};
        Some(i32::from(premultiply(pixels)))
    }).unwrap_or(-1)
}

#[cfg(test)]
mod pixel_tests {
    #[test]
    fn premultiplication_matches_rounded_division_for_every_alpha_and_channel() {
        let mut input = Vec::new();
        for alpha in 0..=255u8 {
            for channel in 0..=255u8 {
                input.extend_from_slice(&[channel, 255 - channel, channel ^ alpha, alpha]);
            }
        }
        let mut expected = input.clone();
        for pixel in expected.chunks_exact_mut(4) {
            let a = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * a + 127) / 255) as u8;
            }
        }
        assert!(!super::premultiply(&mut input));
        assert_eq!(input, expected);
        for count in 0..130 {
            let mut bytes = vec![255; 1 + 4 * count + 3];
            assert!(super::premultiply(&mut bytes[1..]));
            assert!(bytes.iter().all(|&b| b == 255));
            if count != 0 {
                bytes[4 * count] = 77;
                assert!(!super::premultiply(&mut bytes[1..]));
                assert_eq!(&bytes[4 * count - 3..], &[77, 77, 77, 77, 255, 255, 255]);
            }
        }
    }
    #[test]
    fn packed_channels_do_not_bleed_at_sparse_alpha_edges() {
        for offset in 0..8 {
            for edge in 0..70 {
                let mut bytes = vec![0x62; offset];
                for i in 0..70 {
                    let alpha = if i == edge { 113 } else { 255 };
                    bytes.extend_from_slice(&[i * 3, 255 - i, i * 2, alpha]);
                }
                bytes.extend_from_slice(&[17, 8]);
                let mut expected = bytes.clone();
                for ch in &mut expected[offset + edge as usize * 4..][..3] {
                    *ch = ((u32::from(*ch) * 113 + 127) / 255) as u8;
                }
                assert!(!super::premultiply(&mut bytes[offset..]));
                assert_eq!(bytes, expected);
            }
        }
    }
    #[test]
    fn see_through_pixels_are_premultiplied_and_opaque_pictures_are_left_alone() {
        let mut opaque=[10,20,30,255,255,0,7,255];
        assert!(super::premultiply(&mut opaque));
        assert_eq!(opaque,[10,20,30,255,255,0,7,255]);
        let mut mixed=[255,128,1,128, 9,9,9,255, 200,100,50,0, 255,255,255,254];
        assert!(!super::premultiply(&mut mixed));
        assert_eq!(mixed,[128,64,1,128, 9,9,9,255, 0,0,0,0, 254,254,254,254]);
        // Leading opaque prefix before first translucent pixel must remain untouched while tail premultiplies.
        let mut late=[12,34,56,255, 78,90,12,255, 200,100,50,1, 255,0,255,127, 42,43,44,0];
        assert!(!super::premultiply(&mut late));
        assert_eq!(late,[12,34,56,255, 78,90,12,255, 1,0,0,1, 127,0,127,127, 0,0,0,0]);
    }
}

mod input_queue;

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_uploadCreate(mut env:JNIEnv,_class:JClass,request:JString)->jlong {
    create_file_transfer(&mut env, request, false)
}
fn create_file_transfer(env: &mut JNIEnv, request: JString, receiving: bool) -> jlong {
    let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||->anyhow::Result<u64>{
        let request:String=env.get_string(&request)?.into();uploads::create(serde_json::from_str(&request)?,receiving)
    }));
    match result {
        Ok(Ok(id))=>id as jlong,
        _=>{let _=env.throw_new("java/lang/IllegalStateException",if receiving {"Could not start file download"} else {"Could not start file upload"});0}
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_uploadPoll(mut env:JNIEnv,_class:JClass,handle:jlong)->jstring {
    string(&mut env,uploads::poll(handle as u64).to_string())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_uploadDestroy(_env:JNIEnv,_class:JClass,handle:jlong) {uploads::destroy(handle as u64);}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_downloadCreate(mut env:JNIEnv,_class:JClass,request:JString)->jlong {
    create_file_transfer(&mut env, request, true)
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_downloadPoll(mut env:JNIEnv,_class:JClass,handle:jlong)->jstring {
    string(&mut env,uploads::poll(handle as u64).to_string())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_downloadDestroy(_env:JNIEnv,_class:JClass,handle:jlong) {uploads::destroy(handle as u64);}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_forwardCreate(mut env: JNIEnv, _class: JClass, request: JString) -> jlong {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<u64> {
        let request: String = env.get_string(&request)?.into();
        forwards::create(serde_json::from_str(&request)?)
    }));
    match result {
        Ok(Ok(id)) => id as jlong,
        error => {
            let message = match error {Ok(Err(e))=>e.to_string(),_=>"Could not start forward".into()};
            let _=env.throw_new("java/lang/IllegalStateException",message);
            0
        }
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_forwardPoll(mut env: JNIEnv, _class: JClass, id: jlong) -> jstring {
    let value = std::panic::catch_unwind(||forwards::poll(id as u64)).unwrap_or_else(|_|serde_json::json!({"phase":"failed"}));
    string(&mut env,value.to_string())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_forwardDestroy(_env: JNIEnv, _class: JClass, id: jlong) {
    let _=std::panic::catch_unwind(||forwards::destroy(id as u64));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_networkCommand(mut env: JNIEnv, _class: JClass, request: JString) -> jstring {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<String> {
        let request: String = env.get_string(&request)?.into();
        #[cfg(target_os = "android")]
        return rex_core::network::command(&request);
        #[cfg(not(target_os = "android"))]
        { let _ = request; anyhow::bail!("Android networking bridge is unavailable on this platform") }
    }));
    let response = match result {Ok(Ok(v))=>v,Ok(Err(e))=>serde_json::json!({"error":e.to_string()}).to_string(),Err(_)=>"{\"error\":\"Network command failed\"}".into()};
    string(&mut env,response)
}


#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_shulhi_rex_NativeBridge_probeServer(
    mut env: JNIEnv, _class: JClass, endpoint: JString, built_in: jni::sys::jboolean, key: JString,
) -> jstring {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<serde_json::Value> {
        let endpoint: String = env.get_string(&endpoint)?.into();
        let key: String = env.get_string(&key)?.into();
        use std::time::Duration;
        let endpoint = rex_core::transport::Endpoint::new(&endpoint, Duration::from_secs(4))?;
        #[cfg(target_os = "android")]
        let endpoint = endpoint.with_probe_options(built_in != 0, &key);
        #[cfg(not(target_os = "android"))]
        let _ = (built_in, key);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let result = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut control = rex_core::control::Control::connect(endpoint, None, Default::default()).await?;
                let version = control.call("server.version", serde_json::json!({})).await?;
                Ok::<_, anyhow::Error>(version)
            }).await?
        });
        runtime.shutdown_background();
        result
    }));
    let response = match result {
        Ok(Ok(version)) => serde_json::json!({"version":version["rex_version"]}),
        Ok(Err(error)) => serde_json::json!({"error":format!("{error:#}")}),
        Err(_) => serde_json::json!({"error":"Connection check failed"}),
    };
    string(&mut env,response.to_string())
}
