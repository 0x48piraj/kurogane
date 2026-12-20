use tanso::*;

use crate::ipc::envelope::*;
use crate::spec::SandboxMode;

/// Minimum message size for shared-memory transport.
///
/// Smaller messages are sent inline.
pub const SHM_THRESHOLD: usize = if cfg!(target_os = "windows") {
    256 * 1024
} else if cfg!(target_os = "macos") {
    32 * 1024
} else {
    96 * 1024
};

/// Name of every IPC message in either direction. The envelope says what it
/// is.
pub const IPC_MESSAGE: &str = "kurogane_ipc";

/// Returns whether `message` is one of Kurogane's IPC messages.
pub fn is_ipc_message(message: &ProcessMessage) -> bool {
    let name = CefString::from(&message.name());
    name.as_slice()
        .is_some_and(|units| units.iter().copied().eq(IPC_MESSAGE.encode_utf16()))
}

/// A message received over CEF with its envelope and its payload.
///
/// An inline payload is read in place in the message that holds it. Where
/// a shared-memory payload lives depends on who sent it. A sandboxed
/// renderer's is copied ([`receive_from_renderer`]); the browser's stays in
/// its region and is read in place ([`receive_from_browser`]).
pub struct ReceivedMessage {
    envelope: Envelope,
    bytes: Bytes,
}

/// Private to this module. Only the receive functions decide which region
/// stays in place (one the browser sent or an unsandboxed renderer's).
enum Bytes {
    /// A region copied out of shared memory.
    Owned(Vec<u8>),
    /// A region at least an envelope long that is read in place.
    Shared(SharedMemoryRegion),
    /// An inline payload read in place. CEF deserialized it into this
    /// process's own memory; no other process writes that memory. The
    /// message keeps it alive.
    Inline {
        _message: ProcessMessage,
        payload: BinaryValue,
    },
    /// An inline message without a payload.
    Empty,
}

/// What the browser receives from a renderer.
pub enum FromRenderer {
    /// A message within [`PAGE_PAYLOAD_MAX`].
    Message(ReceivedMessage),
    /// A message past [`PAGE_PAYLOAD_MAX`] that is refused unread. Only its
    /// envelope was read.
    Oversized(Envelope),
}

impl FromRenderer {
    pub fn envelope(&self) -> Envelope {
        match self {
            Self::Message(message) => message.envelope,
            Self::Oversized(envelope) => *envelope,
        }
    }
}

/// Whether the renderers run in Chromium's sandbox. That decides whether the
/// browser copies their shared memory ([`receive_from_renderer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RendererSandbox {
    /// A renderer is a security boundary. Its shared memory is copied.
    Sandboxed,
    /// A compromised renderer already runs with the user's rights. Its
    /// shared memory is read in place like the browser's.
    Unsandboxed,
}

impl RendererSandbox {
    /// Returns `mode` as a renderer sandbox. The match is exhaustive; a new
    /// sandbox mode decides whether it copies.
    pub(crate) fn of(mode: SandboxMode) -> Self {
        match mode {
            SandboxMode::Chromium => Self::Sandboxed,
            SandboxMode::Disabled => Self::Unsandboxed,
        }
    }
}

impl ReceivedMessage {
    pub fn envelope(&self) -> Envelope {
        self.envelope
    }

    pub fn payload(&self) -> &[u8] {
        match &self.bytes {
            Bytes::Owned(payload) => payload,
            Bytes::Inline { payload, .. } => raw_bytes(payload),
            Bytes::Empty => &[],
            Bytes::Shared(region) => {
                // SAFETY: only shared_message makes a Shared; its callers
                // stand for the region (see receive_from_browser and
                // receive_from_renderer)
                let bytes = unsafe { in_place(region) };
                bytes.get(ENVELOPE_SIZE..).unwrap_or_default()
            }
        }
    }
}

/// Receives a message from the browser on the renderer's side. A shared
/// region is read in place. That saves a copy of every large response and
/// stream chunk the page receives.
///
/// # Safety
///
/// `message` must come from the browser like every message a renderer
/// receives. The browser is the only process that wrote the region.
/// CEF's shared message builder gives up its view when it sends the
/// message. Nothing writes the region while this process reads it.
pub unsafe fn receive_from_browser(message: &ProcessMessage) -> Option<ReceivedMessage> {
    let Some(region) = shared_region(message) else {
        return receive_inline(message);
    };
    // SAFETY: the caller guarantees the browser sent the region
    unsafe { shared_message(region) }
}

/// Receives a message from a renderer on the browser's side.
///
/// A sandboxed renderer's shared region is copied once here. The renderer
/// is a security boundary then. A compromised one could keep writing its
/// side of the region (CEF maps it writable in both processes). The copy
/// lets the ACL and the subsystem that runs the message read the same
/// bytes. Nothing in the browser borrows memory another process writes.
///
/// An unsandboxed renderer's region is read in place the way a renderer
/// reads the browser's. An honest renderer gave up its view when it sent it. A
/// compromised one already runs with the user's rights and could write this
/// process's memory directly. The copy would protect nothing and cost every
/// large upload.
///
/// A message past [`PAGE_PAYLOAD_MAX`] is refused in either mode before its
/// payload is read or copied. The renderer picks a region's size. A page
/// with no rights thus cannot make the browser allocate it.
pub fn receive_from_renderer(
    message: &ProcessMessage,
    sandbox: RendererSandbox,
) -> Option<FromRenderer> {
    let Some(region) = shared_region(message) else {
        let received = receive_inline(message)?;
        if received.payload().len() > PAGE_PAYLOAD_MAX {
            return Some(FromRenderer::Oversized(received.envelope));
        }
        return Some(FromRenderer::Message(received));
    };
    if exceeds_page_limit(region.size()) {
        // SAFETY: `shared_region` keeps only regions of at least an envelope
        // that CEF maps while `region` lives
        let envelope = unsafe { copy_envelope(region.memory() as *const u8) }?;
        return Some(FromRenderer::Oversized(envelope));
    }
    let received = match sandbox {
        RendererSandbox::Sandboxed => {
            // SAFETY: CEF keeps the region mapped for `size()` bytes while
            // `region` lives (past this call)
            let (envelope, payload) =
                unsafe { copy_shared(region.memory() as *const u8, region.size()) }?;
            ReceivedMessage {
                envelope,
                bytes: Bytes::Owned(payload),
            }
        }
        // SAFETY: deliberately weaker than shared_message asks. Only a
        // compromised renderer could still write the region; unsandboxed it
        // could already write this process's memory directly
        RendererSandbox::Unsandboxed => unsafe { shared_message(region) }?,
    };
    Some(FromRenderer::Message(received))
}

/// Returns whether a renderer's region of `size` bytes holds more payload
/// than [`PAGE_PAYLOAD_MAX`].
fn exceeds_page_limit(size: usize) -> bool {
    size.saturating_sub(ENVELOPE_SIZE) > PAGE_PAYLOAD_MAX
}

/// Message left in its shared region to be read in place.
///
/// # Safety
///
/// As for [`in_place`]. The region must stay unwritten by other processes
/// while the message lives.
unsafe fn shared_message(region: SharedMemoryRegion) -> Option<ReceivedMessage> {
    // SAFETY: the caller's guarantee
    let (envelope, _) = parse_envelope(unsafe { in_place(&region) })?;
    Some(ReceivedMessage {
        envelope,
        bytes: Bytes::Shared(region),
    })
}

/// Returns the shared-memory region of `message` when it has one that is
/// mapped and holds at least an envelope.
fn shared_region(message: &ProcessMessage) -> Option<SharedMemoryRegion> {
    message.shared_memory_region().filter(|region| {
        region.is_valid() != 0 && region.size() >= ENVELOPE_SIZE && !region.memory().is_null()
    })
}

/// Returns the bytes of shared region `region` in place.
///
/// # Safety
///
/// `region` must stay unwritten by other processes while the returned slice
/// lives. It must be one the browser sent (see [`receive_from_browser`]). A
/// sandboxed renderer's region is copied instead ([`copy_shared`]).
unsafe fn in_place(region: &SharedMemoryRegion) -> &[u8] {
    let base = region.memory() as *const u8;
    if base.is_null() {
        return &[];
    }
    // SAFETY: `region` keeps `size()` bytes mapped while it lives and the
    // slice cannot outlive it; the caller guarantees that nothing writes them
    unsafe { std::slice::from_raw_parts(base, region.size()) }
}

/// Copies a shared-memory message's envelope out of its region and decodes
/// it.
///
/// # Safety
///
/// `base` must be readable for [`ENVELOPE_SIZE`] bytes for the duration of
/// the call. Another process may write them meanwhile. They are only copied
/// by raw pointer and never borrowed as a slice.
unsafe fn copy_envelope(base: *const u8) -> Option<Envelope> {
    if base.is_null() {
        return None;
    }
    let mut header = [0u8; ENVELOPE_SIZE];
    // SAFETY: the caller guarantees ENVELOPE_SIZE readable bytes at `base`;
    // `header` is a buffer of its own. A sender still writing makes this a
    // racy read of plain bytes. Chromium accepts that for shared memory; copy
    // first and validate the copy after
    unsafe { std::ptr::copy_nonoverlapping(base, header.as_mut_ptr(), ENVELOPE_SIZE) };
    parse_envelope(&header).map(|(envelope, _)| envelope)
}

/// Copies a shared-memory message (its envelope then its payload) out of its
/// region.
///
/// # Safety
///
/// `base` must be readable for `len` bytes for the duration of the call.
/// Another process may write them meanwhile. They are only copied by raw
/// pointer and never borrowed as a slice.
unsafe fn copy_shared(base: *const u8, len: usize) -> Option<(Envelope, Vec<u8>)> {
    if base.is_null() || len < ENVELOPE_SIZE {
        return None;
    }
    // SAFETY: the caller guarantees `len` readable bytes at `base` (at least
    // an envelope's). A malformed message costs no copy; the envelope is
    // validated before the payload is copied
    let envelope = unsafe { copy_envelope(base) }?;
    let size = len - ENVELOPE_SIZE;
    let mut payload = Vec::with_capacity(size);
    // SAFETY: as above for the source; `payload` has room for `size` bytes
    // and the copy initializes them before set_len exposes them. The buffer
    // is not zeroed first; the copy writes every byte
    unsafe {
        std::ptr::copy_nonoverlapping(base.add(ENVELOPE_SIZE), payload.as_mut_ptr(), size);
        payload.set_len(size);
    }
    Some((envelope, payload))
}

/// Builds a ProcessMessage from an envelope and payload.
///
/// Uses shared-memory transport for large messages and falls back to
/// inline transport if shared memory is unavailable.
pub fn build_message(envelope: &Envelope, payload: &[u8]) -> Option<ProcessMessage> {
    build_message_parts(envelope, &[payload])
}

/// Builds a ProcessMessage from an envelope and payload segments.
///
/// The payload is assembled directly from the provided slices.
pub fn build_message_parts(envelope: &Envelope, parts: &[&[u8]]) -> Option<ProcessMessage> {
    let total_payload: usize = parts.iter().map(|p| p.len()).sum();
    let total_size = ENVELOPE_SIZE + total_payload;

    if total_size < SHM_THRESHOLD {
        build_inline_parts(envelope, parts)
    } else {
        build_shm_parts(envelope, parts).or_else(|| build_inline_parts(envelope, parts))
    }
}

/// Builds an inline ProcessMessage with the envelope's bytes in one binary
/// value and the payload in a second. CEF converts every ListValue entry on
/// both sides. Two entries cost less than an int per envelope field.
fn build_inline_parts(envelope: &Envelope, parts: &[&[u8]]) -> Option<ProcessMessage> {
    let msg = process_message_create(&CefString::from(IPC_MESSAGE))?;
    let args = msg.argument_list()?;

    let mut header = binary_value_create(Some(&encode_envelope_bytes(envelope)))?;
    args.set_binary(0, &mut header);

    let total_payload: usize = parts.iter().map(|p| p.len()).sum();
    if total_payload > 0 {
        if parts.len() == 1 {
            let mut binary = binary_value_create(Some(parts[0]))?;
            args.set_binary(1, &mut binary);
        } else {
            let mut buf = Vec::with_capacity(total_payload);
            for part in parts {
                buf.extend_from_slice(part);
            }
            let mut binary = binary_value_create(Some(&buf))?;
            args.set_binary(1, &mut binary);
        }
    }

    Some(msg)
}

fn build_shm_parts(envelope: &Envelope, parts: &[&[u8]]) -> Option<ProcessMessage> {
    let total_payload: usize = parts.iter().map(|p| p.len()).sum();
    let total_size = ENVELOPE_SIZE + total_payload;
    let builder = shared_process_message_builder_create(&CefString::from(IPC_MESSAGE), total_size)?;
    if builder.is_valid() == 0 {
        return None;
    }

    // SAFETY: `builder.memory()` remains valid and writable for `total_size`
    // bytes throughout `builder`'s lifetime. Total written bytes (`ENVELOPE_SIZE`
    // plus payload parts) equal `total_size` and keep all offsets strictly in
    // bounds. Sources are distinct Rust buffers outside the newly mapped region
    // as `copy_nonoverlapping` requires
    unsafe {
        let ptr = builder.memory() as *mut u8;
        let env_bytes = encode_envelope_bytes(envelope);
        std::ptr::copy_nonoverlapping(env_bytes.as_ptr(), ptr, ENVELOPE_SIZE);
        let mut offset = ENVELOPE_SIZE;
        for part in parts {
            std::ptr::copy_nonoverlapping(part.as_ptr(), ptr.add(offset), part.len());
            offset += part.len();
        }
    }

    builder.build()
}

/// Receives a message sent inline. Its envelope's bytes and its payload (when
/// it has one) are both read in place.
fn receive_inline(message: &ProcessMessage) -> Option<ReceivedMessage> {
    let args = message.argument_list()?;
    let header = args.binary(0)?;
    let (envelope, rest) = parse_envelope(raw_bytes(&header))?;
    if !rest.is_empty() {
        return None;
    }
    let bytes = match args.binary(1) {
        Some(payload) => Bytes::Inline {
            _message: message.clone(),
            payload,
        },
        None => Bytes::Empty,
    };
    Some(ReceivedMessage { envelope, bytes })
}

/// Returns the bytes of `binary` in place.
fn raw_bytes(binary: &BinaryValue) -> &[u8] {
    let data = binary.raw_data() as *const u8;
    let size = binary.size();
    if data.is_null() || size == 0 {
        return &[];
    }
    // SAFETY: CEF keeps `size` bytes at `raw_data` while the value lives and
    // the slice cannot outlive it; a received value's bytes are this
    // process's own copy that nothing writes
    unsafe { std::slice::from_raw_parts(data, size) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> Envelope {
        Envelope {
            version: ENVELOPE_VERSION,
            subsystem: 1,
            opcode: 2,
            flags: 0,
            correlation_id: 7,
            payload_kind: 0,
        }
    }

    fn copied(region: &[u8]) -> Option<(Envelope, Vec<u8>)> {
        // SAFETY: `region` is readable for its length during the call
        unsafe { copy_shared(region.as_ptr(), region.len()) }
    }

    #[test]
    fn decode_shm_rejects_wrong_version() {
        let mut region = encode_envelope_bytes(&envelope()).to_vec();
        region.extend_from_slice(b"payload");
        assert_eq!(copied(&region).map(|(e, _)| e.correlation_id), Some(7));
        for version in [0, ENVELOPE_VERSION.wrapping_add(1), 0xFF] {
            region[0] = version;
            assert!(copied(&region).is_none(), "version {version} was accepted");
        }
        assert!(copied(&region[..ENVELOPE_SIZE - 1]).is_none());
        assert!(copied(&[]).is_none());
        // SAFETY: a null pointer is refused before it is read
        assert!(unsafe { copy_shared(std::ptr::null(), 64) }.is_none());
    }

    #[test]
    fn a_page_region_past_the_limit_is_refused() {
        let at_limit = ENVELOPE_SIZE + PAGE_PAYLOAD_MAX;
        assert!(!exceeds_page_limit(at_limit));
        assert!(exceeds_page_limit(at_limit + 1));
        assert!(!exceeds_page_limit(ENVELOPE_SIZE));
        assert!(!exceeds_page_limit(0));
        // The whole of MESSAGE_MAX fits behind the longest command header
        assert!(!exceeds_page_limit(
            ENVELOPE_SIZE + 2 + MAX_CMD_LEN + MESSAGE_MAX
        ));
    }

    #[test]
    fn an_oversized_message_is_known_by_its_envelope_alone() {
        let header = encode_envelope_bytes(&envelope());
        // SAFETY: `header` is readable for an envelope's bytes during the call
        let decoded = unsafe { copy_envelope(header.as_ptr()) };
        assert_eq!(
            decoded.map(|e| (e.subsystem, e.opcode, e.correlation_id)),
            Some((1, 2, 7))
        );
        // SAFETY: a null pointer is refused before it is read
        assert!(unsafe { copy_envelope(std::ptr::null()) }.is_none());
    }
}
