use core::arch::asm;

use crate::{
    cpu,
    interrupts,
    clock,
    keyboard,
    memory,
    serial_write,
    serial_write_u64,
    terminal,
};

const INPUT_CAPACITY: usize = 80;

fn print_prompt() {
    serial_write(b"\r\nshinu> ");
}

fn print_banner() {
    serial_write(b"\r\nWelcome to Shinu OS.\r\n");
    serial_write(b"Type 'help' to list available commands.\r\n");
}

fn print_help() {
    serial_write(b"Available commands:\r\n");
    serial_write(b"  help     Show this command list\r\n");
    serial_write(b"  clear    Clear the console\r\n");
    serial_write(b"  info     Show CPU information\r\n");
    serial_write(b"  memory   Show physical memory information\r\n");
    serial_write(b"  uptime   Show time since kernel start\r\n");
    serial_write(b"  version  Show Shinu build information\r\n");
}

fn print_cpu_info() {
    let info = cpu::identify();

    serial_write(b"Vendor: ");
    serial_write(&info.vendor);
    serial_write(b"\r\nBrand: ");
    serial_write(info.brand());
    serial_write(b"\r\nFamily/model/stepping: ");
    serial_write_u64(info.family as u64);
    serial_write(b"/");
    serial_write_u64(info.model as u64);
    serial_write(b"/");
    serial_write_u64(info.stepping as u64);
    serial_write(b"\r\nPhysical address width: ");
    serial_write_u64(info.physical_address_bits as u64);
    serial_write(b" bits\r\nLinear address width: ");
    serial_write_u64(info.linear_address_bits as u64);
    serial_write(b" bits\r\n");
}

fn print_memory_info() {
    serial_write(b"Usable regions: ");
    serial_write_u64(memory::region_count() as u64);
    serial_write(b"\r\nUsable physical memory: ");
    serial_write_u64(memory::usable_bytes());
    serial_write(b" bytes\r\nPage size: ");
    serial_write_u64(memory::PAGE_SIZE);
    serial_write(b" bytes\r\n");
}

fn print_uptime() {
    let ticks = clock::ticks();
    let uptime_millis = clock::uptime_millis();

    serial_write(b"Timer ticks: ");
    serial_write_u64(ticks);
    serial_write(b"\r\nUptime: ");
    serial_write_u64(uptime_millis / 1_000);
    serial_write(b".");
    let centiseconds = (uptime_millis % 1_000) / 10;
    if centiseconds < 10 {
        serial_write(b"0");
    }
    serial_write_u64(centiseconds);
    serial_write(b" seconds\r\n");
    serial_write(b"SHINU_CLOCK_UPTIME_OK\r\n");
}

fn execute_command(command: &[u8]) {
    if command.is_empty() {
        return;
    }

    serial_write(b"SHINU_SHELL_COMMAND=");
    serial_write(command);
    serial_write(b"\r\n");

    match command {
        b"help" => {
            print_help();
            serial_write(b"SHINU_SHELL_HELP_OK\r\n");
        }
        b"clear" => {
            let _ = terminal::clear();
            serial_write(b"Console cleared.\r\n");
        }
        b"info" => print_cpu_info(),
        b"memory" | b"mem" => print_memory_info(),
        b"uptime" => print_uptime(),
        b"version" => serial_write(b"Shinu OS 0.1.0-dev (x86_64)\r\n"),
        _ => {
            serial_write(b"Unknown command: ");
            serial_write(command);
            serial_write(b"\r\nType 'help' for available commands.\r\n");
        }
    }
}

/// Starts the early interactive shell. Input is received through the PS/2
/// IRQ1 driver; output is mirrored to the framebuffer and COM1 serial console.
pub fn run() -> ! {
    print_banner();
    serial_write(b"SHINU_SHELL_READY\r\n");
    print_prompt();

    let mut input = [0u8; INPUT_CAPACITY];
    let mut length = 0usize;

    interrupts::enable();

    loop {
        if let Some(character) = keyboard::pop_char() {
            match character {
                b'\n' => {
                    serial_write(b"\r\n");
                    execute_command(&input[..length]);
                    length = 0;
                    print_prompt();
                }
                0x08 => {
                    if length > 0 {
                        length -= 1;
                        serial_write(b"\x08 \x08");
                    }
                }
                0x20..=0x7E => {
                    if length < INPUT_CAPACITY {
                        input[length] = character.to_ascii_lowercase();
                        length += 1;
                        serial_write(&[character]);
                    }
                }
                _ => {}
            }
        } else {
            unsafe {
                asm!("hlt", options(nomem, nostack));
            }
        }
    }
}
