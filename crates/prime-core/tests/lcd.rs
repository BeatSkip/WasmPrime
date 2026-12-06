//! P3 display & GDI verification: `LCD_MAGIC`, `GetActiveLCD`, virtual panes,
//! headless pixel path, and real firmware framebuffer painting.

mod support;

use prime_core::svc;
use support::{boot, call, scratch, SERIAL};

const RGB_SET_BK_COLOR: u32 = 0x10067;
const RGB_SET_COLOR: u32 = 0x10068;
const GET_PIXEL: u32 = 0x1006f;
const SET_PIXEL: u32 = 0x10070;
const CLEAR_SCREEN: u32 = 0x1007e;
const SET_TO_REAL_LCD: u32 = 0x10085;
const SET_TO_VIRTUAL_LCD: u32 = 0x10086;
const CREATE_VIRTUAL_LCD: u32 = 0x10087;
const DELETE_VIRTUAL_LCD: u32 = 0x10088;
const BIT_BLT: u32 = 0x10089;
const SET_ACTIVE_LCD: u32 = 0x1008b;
const GET_ACTIVE_LCD: u32 = 0x1008d;
const GET_WINDOW_SIZE: u32 = 0x10094;
const SET_SUPPORT_DOUBLE_LCD: u32 = 0x102c5;

fn peek16(soc: &prime_core::Soc, addr: u32) -> u16 {
    let off = (addr - soc.cpu.bus.base) as usize;
    let b = &soc.cpu.bus.ram[off..off + 2];
    u16::from_le_bytes([b[0], b[1]])
}

fn peek32(soc: &prime_core::Soc, addr: u32) -> u32 {
    let off = (addr - soc.cpu.bus.base) as usize;
    let b = &soc.cpu.bus.ram[off..off + 4];
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[test]
fn get_active_lcd_returns_double_pointer_with_exact_p3_magic_layout() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };

    assert!(svc::active_lcd(&soc.cpu).is_none(), "no LCD allocated before first call");
    let cell_va = call(&mut soc, GET_ACTIVE_LCD, [0; 4]);
    assert_ne!(cell_va, 0);
    let cell_va2 = call(&mut soc, GET_ACTIVE_LCD, [0; 4]);
    assert_eq!(cell_va, cell_va2, "GetActiveLCD pointer cell is stable across calls");

    let magic_va = peek32(&soc, cell_va);
    assert_eq!(peek16(&soc, magic_va + 0x00), 0x5850, "SomeVal tag");
    assert_eq!(peek16(&soc, magic_va + 0x02), 320, "x_res");
    assert_eq!(peek16(&soc, magic_va + 0x04), 240, "y_res");
    assert_eq!(peek16(&soc, magic_va + 0x06), 32, "pixel_bits");
    assert_eq!(peek16(&soc, magic_va + 0x08), 1280, "bytes_per_line");
    assert_eq!(peek16(&soc, magic_va + 0x0a), 2, "brightness_level");
    assert_eq!(peek32(&soc, magic_va + 0x0c), 8, "real pane unk1_0");
    let buf_va = peek32(&soc, magic_va + 0x10);
    assert_eq!(buf_va, magic_va + 0x14, "contiguous pane buffer sits right after LCD_MAGIC");

    let info = svc::active_lcd(&soc.cpu).expect("active_lcd populated");
    assert_eq!(info.cell_va, cell_va);
    assert_eq!(info.magic_va, magic_va);
    assert_eq!(info.buffer_va, buf_va);
    assert_eq!((info.width, info.height, info.pixel_bits, info.stride), (320, 240, 32, 1280));
}

#[test]
fn clear_screen_set_pixel_virtual_lcd_and_bitblt_round_trip_headlessly() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };

    let cell_va = call(&mut soc, GET_ACTIVE_LCD, [0; 4]);
    let real_magic = peek32(&soc, cell_va);
    let real_buf = peek32(&soc, real_magic + 0x10);

    // Clear real screen to navy (0x112233) and set one orange pixel (0xFF8800) at (10, 5).
    call(&mut soc, RGB_SET_BK_COLOR, [0x0011_2233, 0, 0, 0]);
    call(&mut soc, RGB_SET_COLOR, [0x00ff_8800, 0, 0, 0]);
    call(&mut soc, CLEAR_SCREEN, [0, 0, 0, 0]);
    let written = call(&mut soc, SET_PIXEL, [10, 5, 0x00ff_8800, 0]);
    assert_eq!(written, 0xffff_8800, "SetPixel returns 0xFF000000 | color");
    assert_eq!(call(&mut soc, GET_PIXEL, [10, 5, 0, 0]), 0x00ff_8800);
    assert_eq!(call(&mut soc, GET_PIXEL, [0, 0, 0, 0]), 0x0011_2233);

    // Verify little-endian BGRA byte order in guest RAM at (10, 5): 0x00, 0x88, 0xFF, 0xFF.
    let px_va = real_buf + 5 * 1280 + 10 * 4;
    let px_off = (px_va - soc.cpu.bus.base) as usize;
    assert_eq!(
        &soc.cpu.bus.ram[px_off..px_off + 4],
        &[0x00, 0x88, 0xff, 0xff],
        "guest pixel word 0xFFFF8800 is stored as B,G,R,0xFF in little-endian RAM"
    );

    // Create a virtual LCD (64x32), switch to it without copy, draw a green pixel,
    // and BitBlt it back onto the real pane at (20, 30).
    let vlcd = call(&mut soc, CREATE_VIRTUAL_LCD, [64, 32, 0, 0]);
    assert_ne!(vlcd, 0);
    assert_eq!(peek32(&soc, vlcd), vlcd + 0x100, "GuestLCD.lcdMagicPtr points to +0x100");
    assert_eq!(peek16(&soc, vlcd + 0x100), 0x5850);
    assert_eq!(peek16(&soc, vlcd + 0x108), 256, "64px * 4B tight stride");
    assert_eq!(peek32(&soc, vlcd + 0x110), vlcd + 0x114, "virtual pixels at +0x114");

    call(&mut soc, SET_TO_VIRTUAL_LCD, [vlcd, 0, 0, 0]);
    assert_eq!(peek32(&soc, cell_va), vlcd + 0x100, "*GetActiveLCD() follows active pane");
    call(&mut soc, SET_PIXEL, [3, 4, 0x0000_cc44, 0]);

    // _BitBlt(real_magic, dx=20, dy=30, w=16, h=16, src=vlcd, sx=0, sy=0, rop=0)
    let sp = scratch(&soc, 15);
    soc.cpu.bus.write32(sp + 8, 16);    // h
    soc.cpu.bus.write32(sp + 12, vlcd); // srcVp
    soc.cpu.bus.write32(sp + 16, 0);    // sx
    soc.cpu.bus.write32(sp + 20, 0);    // sy
    soc.cpu.bus.write32(sp + 24, 0);    // rop = SRCCOPY
    call(&mut soc, BIT_BLT, [real_magic, 20, 30, 16]);

    call(&mut soc, SET_TO_REAL_LCD, [0, 0, 0, 0]);
    assert_eq!(peek32(&soc, cell_va), real_magic, "SetToRealLCD restores *GetActiveLCD()");
    assert_eq!(call(&mut soc, GET_PIXEL, [23, 34, 0, 0]), 0x0000_cc44);

    // DeleteVirtualLCD while active falls back cleanly to real LCD.
    call(&mut soc, SET_ACTIVE_LCD, [vlcd, 0, 0, 0]);
    call(&mut soc, DELETE_VIRTUAL_LCD, [vlcd, 0, 0, 0]);
    assert_eq!(peek32(&soc, cell_va), real_magic);

    assert_eq!(call(&mut soc, GET_WINDOW_SIZE, [0, 0, 9, 4]), 10 * 5 * 4 + 0x14);
    assert_eq!(call(&mut soc, SET_SUPPORT_DOUBLE_LCD, [u32::MAX, 0, 0, 0]), 0);
    assert_eq!(call(&mut soc, SET_SUPPORT_DOUBLE_LCD, [1, 0, 0, 0]), u32::MAX);
}

#[test]
fn real_firmware_boot_paints_non_blank_home_ui_into_window1_bufferstart() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };

    let report = soc.run(45_000_000);
    assert!(matches!(report.stop, prime_core::StopReason::Budget));

    let lcd = svc::active_lcd(&soc.cpu).expect("firmware called GetActiveLCD during bring-up");
    assert_eq!((lcd.width, lcd.height, lcd.pixel_bits, lcd.stride), (320, 240, 32, 1280));

    let off = (lcd.buffer_va - soc.cpu.bus.base) as usize;
    let fb = &soc.cpu.bus.ram[off..off + 320 * 240 * 4];
    let non_zero_pixels = fb
        .chunks_exact(4)
        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        .count();
    let mut distinct = std::collections::BTreeSet::new();
    for px in fb.chunks_exact(4) {
        distinct.insert([px[0], px[1], px[2]]);
    }
    eprintln!(
        "P3 real firmware framebuffer @ 0x{:08x}: {}/76800 non-zero RGB pixels, {} distinct colours",
        lcd.buffer_va,
        non_zero_pixels,
        distinct.len()
    );
    assert!(
        non_zero_pixels > 10_000 && distinct.len() > 8,
        "firmware's native GDI rendered a multi-colour calculator screen into window1_bufferstart \
         (got {non_zero_pixels} non-zero pixels, {} colours)",
        distinct.len()
    );
}
