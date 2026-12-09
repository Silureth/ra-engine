fn main() {
    use std::mem::size_of;
    println!("Uop {}  Instruction {}  Stop {}  Result<(),Stop> {}  Result<u32,Stop> {}  Opd {}",
        size_of::<ra_x86::uop::Uop>(), size_of::<iced_x86::Instruction>(), size_of::<ra_x86::Stop>(),
        size_of::<Result<(), ra_x86::Stop>>(), size_of::<Result<u32, ra_x86::Stop>>(), size_of::<ra_x86::uop::Opd>());
}
