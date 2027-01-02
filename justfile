set windows-shell := ["cmd.exe", "/c"]

build-trampoline *args:
	cargo rustc {{args}} -p outpost --features trampoline --bin op-shim -- -C panic=abort
