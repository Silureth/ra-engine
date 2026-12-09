//! Raw interpreter speed: a register loop and a memory loop.
use ra_x86::pe::{Pe, Section};
use ra_x86::{Flow, Host, Machine};

struct NoHost;
impl Host for NoHost {
    fn hook(&mut self, _: &mut Machine, _: u32) -> Flow {
        Flow::Stop("no hooks".into())
    }
}

fn run(name: &str, code: &[u8]) {
    let pe = Pe {
        image_base: 0x40_0000,
        image_size: 0x20_0000,
        entry_point: 0x40_1000,
        sections: vec![Section { name: ".text".into(), virtual_address: 0x1000, virtual_size: code.len() as u32, raw: code.to_vec() }],
        imports: vec![],
    };
    let mut m = Machine::new(&pe);
    let t = std::time::Instant::now();
    m.call(&mut NoHost, 0x40_1000, &[]).unwrap();
    let s = t.elapsed().as_secs_f64();
    println!("{name}: {} instructions in {s:.2} s = {:.1} M/s", m.steps, m.steps as f64 / s / 1e6);
}

fn main() {
    // mov ecx,20000000; l: add eax,ecx; dec ecx; jnz l; ret
    run("registers", &[0xb9, 0x40, 0x42, 0x0f, 0x00, 0x01, 0xc8, 0x49, 0x75, 0xfb, 0xc3]);
    // mov ecx,10000000; l: mov edx,[0x500000]; add edx,ecx; mov [0x500000],edx; push edx; pop edx; dec ecx; jnz l; ret
    run(
        "memory+stack",
        &[
            0xb9, 0x80, 0x96, 0x98, 0x00, 0x8b, 0x15, 0x00, 0x00, 0x50, 0x00, 0x01, 0xca, 0x89, 0x15, 0x00, 0x00,
            0x50, 0x00, 0x52, 0x5a, 0x49, 0x75, 0xec, 0xc3,
        ],
    );
}
