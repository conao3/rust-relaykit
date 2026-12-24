.PHONY: check lean lean-vectors
check: lean
	nix fmt -- --ci
	cargo fmt --all -- --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked
	cargo build --locked

lean:
	cd lean && lake build
	cd lean && lake env lean --run Vectors.lean | diff ../tests/fixtures/lean-vectors.json -

lean-vectors:
	cd lean && lake build
	cd lean && lake env lean --run Vectors.lean > ../tests/fixtures/lean-vectors.json
