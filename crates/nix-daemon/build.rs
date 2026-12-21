fn main() -> pds2_build::Result<()> {
	let mut reg = pds2_build::Registry::default();
	pds2_specializer_bytes::register(&mut reg);
	pds2_specializer_protodef::register(&mut reg);
	pds2_specializer_generic::register(&mut reg);
	pds2_build::compile("schema/daemon.pds", &reg)
}
