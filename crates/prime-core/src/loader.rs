//! Loader for an HP Prime OS update image (`HPPrime_OS.img`).
//!
//! Observed layout (Evidence: sha256 80ba5734…, see analysis/):
//! - 32-byte header: `[0]` total length == file length, `[1]` = 0x7d0374,
//!   `[2]` = 0x7d036f, `[3]` = 4, then 0xff fill.
//! - exception vectors start at file offset `0x2018` and are linked at
//!   `0x8000_0000` (verified: vector literals land inside the 8 MiB payload).
//!
//! The image is an *OS update*, not a flash dump: the on-calc bootloader and
//! DDR init are absent, so this loader performs the HLE boot by mapping the
//! payload at [`DEFAULT_BASE`] and entering at the vector table.

pub const VECTOR_FILE_OFFSET: usize = 0x2018;
pub const DEFAULT_BASE: u32 = 0x8000_0000;
pub const DEFAULT_RAM_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub header_total: u32,
    pub header_code_end: u32,
    pub header_aux: u32,
    pub header_version: u32,
    pub payload_offset: usize,
    pub payload_len: usize,
    pub load_base: u32,
}

#[derive(Debug)]
pub enum LoadError {
    NotElf,
    NotElf32,
    Truncated,
    TooShort,
    HeaderMismatch { header_total: u32, file_len: usize },
    PayloadTooLarge { payload: usize },
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::NotElf => write!(f, "not an ELF image"),
            LoadError::NotElf32 => write!(f, "only ELF32 images are supported"),
            LoadError::Truncated => write!(f, "image truncated inside a header or segment"),
            LoadError::TooShort => write!(f, "image shorter than the 32-byte header"),
            LoadError::HeaderMismatch { header_total, file_len } => write!(
                f,
                "header total length {header_total} does not match file length {file_len}"
            ),
            LoadError::PayloadTooLarge { payload } => {
                write!(f, "payload of {payload} bytes does not fit the RAM model")
            }
        }
    }
}

impl std::error::Error for LoadError {}

pub fn parse(image: &[u8]) -> Result<ImageInfo, LoadError> {
    if image.len() < 32 {
        return Err(LoadError::TooShort);
    }
    let u32_at = |o: usize| u32::from_le_bytes([image[o], image[o + 1], image[o + 2], image[o + 3]]);
    let header_total = u32_at(0);
    if header_total as usize != image.len() {
        return Err(LoadError::HeaderMismatch { header_total, file_len: image.len() });
    }
    Ok(ImageInfo {
        header_total,
        header_code_end: u32_at(4),
        header_aux: u32_at(8),
        header_version: u32_at(12),
        payload_offset: 0,
        payload_len: image.len(),
        load_base: DEFAULT_BASE,
    })
}

/// RAM contents for the image plus a zero-filled tail.
pub fn ram_for(image: &[u8], ram_bytes: usize) -> Result<Vec<u8>, LoadError> {
    let info = parse(image)?;
    if info.payload_len > ram_bytes {
        return Err(LoadError::PayloadTooLarge { payload: info.payload_len });
    }
    let mut ram = vec![0u8; ram_bytes];
    // Evidence: the file maps whole at the base — firmware content block-matches
    // PrimeShim's armfir.dat at a constant +0x9ec648, and the exception vector
    // target 0x80741ebc lands on code only under this mapping.
    let copy = image.len().min(ram_bytes);
    ram[..copy].copy_from_slice(&image[..copy]);
    Ok(ram)
}

// ---------------------------------------------------------------- ELF images
//
// PrimeShim retains the firmware as a real ELF (`armfir.elf`, entry 0x30604ae8,
// single LOAD segment at 0x30600000), which removes the need to guess the
// `.img` container layout to get a booting target.

#[derive(Debug, Clone)]
pub struct ElfImage {
    pub entry: u32,
    pub segments: Vec<(u32, Vec<u8>)>,
    /// Address range of the executable, not writable section; empty when the
    /// image has no section headers.
    pub code: std::ops::Range<u32>,
}

/// The largest allocated section that is executable and not writable.
fn code_section(image: &[u8]) -> std::ops::Range<u32> {
    const WRITE: u32 = 1;
    const ALLOC: u32 = 2;
    const EXEC: u32 = 4;
    let u16_at = |o: usize| u16::from_le_bytes([image[o], image[o + 1]]) as usize;
    let word = |o: usize| image.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let table = word(32).unwrap_or(0) as usize;
    let (size, count) = (u16_at(46), u16_at(48));
    let section = |i: usize| {
        let at = table.checked_add(i * size)?;
        at.checked_add(40).filter(|end| *end <= image.len())?;
        let (flags, start, len) = (word(at + 8)?, word(at + 12)?, word(at + 20)?);
        (flags & (WRITE | ALLOC | EXEC) == ALLOC | EXEC).then(|| start..start.saturating_add(len))
    };
    (0..count).filter_map(section).max_by_key(|r| r.len()).unwrap_or(0..0)
}

pub fn is_elf(image: &[u8]) -> bool {
    image.len() > 52 && &image[0..4] == b"ELF"
}

pub fn parse_elf(image: &[u8]) -> Result<ElfImage, LoadError> {
    if !is_elf(image) {
        return Err(LoadError::NotElf);
    }
    if image[4] != 1 {
        return Err(LoadError::NotElf32);
    }
    let u16_at = |o: usize| u16::from_le_bytes([image[o], image[o + 1]]) as usize;
    let u32_at = |o: usize| u32::from_le_bytes([image[o], image[o + 1], image[o + 2], image[o + 3]]);
    let entry = u32_at(24);
    let phoff = u32_at(28) as usize;
    let phentsize = u16_at(42);
    let phnum = u16_at(44);
    let mut segments = Vec::new();
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        if o + 32 > image.len() {
            return Err(LoadError::Truncated);
        }
        let p_type = u32_at(o);
        if p_type != 1 {
            continue; // PT_LOAD only
        }
        let offset = u32_at(o + 4) as usize;
        let vaddr = u32_at(o + 8);
        let filesz = u32_at(o + 16) as usize;
        if offset + filesz > image.len() {
            return Err(LoadError::Truncated);
        }
        segments.push((vaddr, image[offset..offset + filesz].to_vec()));
    }
    Ok(ElfImage { entry, segments, code: code_section(image) })
}
