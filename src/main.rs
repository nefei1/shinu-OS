#![no_std]
#![no_main]

use core::{arch::asm, panic::PanicInfo};

use limine::{
    BaseRevision,
    RequestsEndMarker,
    RequestsStartMarker,
    request::BootloaderInfoRequest,
};

#[used]
#[unsafe(link_section = ".requests_start")]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".requests")]
static BASE_REVISION: BaseRevision = BaseRevision::with_revision(3);

#[used]
#[unsafe(link_section = ".requests")]
static BOOTLOADER_INFO: BootloaderInfoRequest = BootloaderInfoRequest::new();

#[used]
#[unsafe(link_section = ".requests_end")]
static REQUESTS_END: RequestsEndMarker = RequestsEndMarker::new();

const SERIAL_PORT: u16 = 0x3F8;
const SERIAL_LINE_STATUS: u16 = SERIAL_PORT + 5;

#[inline]
fn port_write(port: u16, value: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
fn port_read(port: u16) -> u8 {
    let value: u8;

    unsafe {
        asm!(
            "in al, dx",
            in("dx") port,
            out("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }

    value
}

fn serial_init() {
    // Configure COM1 for 115200 baud, 8 data bits, no parity, one stop bit.
    port_write(SERIAL_PORT + 1, 0x00);
    port_write(SERIAL_PORT + 3, 0x80);
    port_write(SERIAL_PORT, 0x01);
    port_write(SERIAL_PORT + 1, 0x00);
    port_write(SERIAL_PORT + 3, 0x03);
    port_write(SERIAL_PORT + 2, 0xC7);
    port_write(SERIAL_PORT + 4, 0x0B);
}

fn serial_write_byte(byte: u8) {
    // A missing physical UART must not stall kernel startup indefinitely.
    let mut retries = 100_000;

    while retries > 0 {
        if port_read(SERIAL_LINE_STATUS) & 0x20 != 0 {
            break;
        }

        retries -= 1;
        core::hint::spin_loop();
    }

    port_write(SERIAL_PORT, byte);
}

fn serial_write(message: &[u8]) {
    for &byte in message {
        serial_write_byte(byte);
    }
}

fn halt() -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    serial_init();
    serial_write(b"\r\nShinu OS kernel\r\n");
    serial_write(b"Architecture: x86_64\r\n");

    if !BASE_REVISION.is_supported() {
        serial_write(b"ERROR: Limine base revision 3 is not supported.\r\n");
        halt();
    }

    serial_write(b"Limine base revision 3: supported\r\n");

    if BOOTLOADER_INFO.response().is_some() {
        serial_write(b"Bootloader information: available\r\n");
    } else {
        serial_write(b"WARNING: bootloader information was not provided\r\n");
    }

    serial_write(b"SHINU_KERNEL_READY\r\n");
    halt()
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    serial_write(b"\r\nSHINU KERNEL PANIC\r\n");
    halt()
}
