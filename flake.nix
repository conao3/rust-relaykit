{
  description = "Language-neutral communication gateway for AI agents";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];

      imports = [ inputs.treefmt-nix.flakeModule ];

      perSystem =
        { self', pkgs, ... }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in
        {
          packages.default = pkgs.rustPlatform.buildRustPackage {
            pname = "relaykit";
            inherit (cargoToml.package) version;
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.aws-lc ];
            nativeCheckInputs = [ pkgs.cacert ];
            preCheck = ''
              export SSL_CERT_FILE="${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
            '';
            meta = {
              description = "Language-neutral communication gateway for AI agents";
              homepage = "https://github.com/conao3/rust-relaykit";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "relaykit";
              platforms = pkgs.lib.platforms.unix;
            };
          };

          checks.package = self'.packages.default;

          checks.lean = pkgs.runCommand "relaykit-lean" { nativeBuildInputs = [ pkgs.lean4 ]; } ''
            cp -r ${./lean} lean
            chmod -R u+w lean
            cd lean
            lake build
            lake env lean --run Vectors.lean > vectors.json
            diff ${./tests/fixtures/lean-vectors.json} vectors.json
            touch $out
          '';

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              clippy
              gnumake
              lean4
              pkg-config
              rust-analyzer
              rustc
              rustfmt
            ];
          };

          treefmt.programs = {
            nixfmt.enable = true;
            rustfmt = {
              enable = true;
              edition = "2024";
            };
          };
        };
    };
}
