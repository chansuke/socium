{
  description = "A tiny AI Agent";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.crane.url = "github:ipetkov/crane";

  outputs =
    {
      self,
      nixpkgs,
      crane,
      ...
    }:
    let
      # Commands run only in the Linux sandbox; there is no macOS backend.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      # The pinned nixpkgs contains 0.11.0. Require the upstream fix for
      # CVE-2026-87766 without updating unrelated toolchain dependencies.
      sandboxBackend =
        pkgs:
        pkgs.bubblewrap.overrideAttrs (old: rec {
          version = "0.12.0";
          src = pkgs.fetchurl {
            url = "https://github.com/containers/bubblewrap/releases/download/v${version}/bubblewrap-${version}.tar.xz";
            hash = "sha256-l2DQBzY+Orunx0dImRD5+C2fylO6O9MoLjlvo8l6MxQ=";
          };
          meta = old.meta // {
            changelog = "https://github.com/containers/bubblewrap/releases/tag/v${version}";
            license = pkgs.lib.licenses.lgpl21Plus;
          };
        });
      # The pinned nixpkgs contains 0.6.2, which ignores `no_edit` and drops
      # non-ASCII titles from ADR file names. Build the release CI checks with.
      adrs =
        pkgs:
        pkgs.rustPlatform.buildRustPackage (finalAttrs: {
          pname = "adrs";
          version = "0.13.0";
          src = pkgs.fetchFromGitHub {
            owner = "joshrotenberg";
            repo = "adrs";
            tag = "v${finalAttrs.version}";
            hash = "sha256-XBSGK63MEpCy2jNqn2XPUmKXgmmRAYFKPupoRvG5R+8=";
          };
          cargoHash = "sha256-sdkUYSC2OmVIL8b3u6q0Lv9yWRiijTzI7l7ch3tszsc=";
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.oniguruma ];
          meta = {
            description = "Command-line tool for managing Architectural Decision Records";
            homepage = "https://github.com/joshrotenberg/adrs";
            license = with pkgs.lib.licenses; [
              mit
              asl20
            ];
            mainProgram = "adrs";
          };
        });
    in
    {
      formatter = forAllSystems (pkgs: pkgs.nixfmt);

      packages = forAllSystems (
        pkgs:
        let
          lib = pkgs.lib;
          craneLib = crane.mkLib pkgs;
          # Only what the crates build and test with, so that changes to
          # docs or CI do not rebuild the package.
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              # Example files that tests read with include_str!, such as
              # models.toml.example, config.toml.example and agent.md.example.
              (lib.fileset.fileFilter (file: lib.hasSuffix ".example" file.name) ./.)
            ];
          };
          commonArgs = {
            inherit src;
            pname = "socium";
            version = "0.1.0";
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.openssl ];
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            NIX_SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          };
          # Only the shipped binary needs the release profile, whose LTO takes
          # most of a build. The tests run in the package built without it.
          testedArgs = commonArgs // {
            CARGO_PROFILE = "dev";
            CARGO_PROFILE_DEV_DEBUG = "0";
            # The tests mostly wait, for processes and timeouts.
            RUST_TEST_THREADS = "12";
          };
          # Dependencies alone, built from Cargo.toml and Cargo.lock. Its
          # output stays the same until they change, so the Cachix cache
          # serves it to later builds.
          cargoArtifacts = craneLib.buildDepsOnly (commonArgs // { doCheck = false; });
          # Every crate's source, which also holds the license texts that
          # copies of the binary must carry.
          cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };
          package =
            args:
            craneLib.buildPackage (
              args
              // {
                inherit cargoVendorDir;
                nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];
                nativeCheckInputs = [
                  pkgs.gitMinimal
                  pkgs.ripgrep
                ]
                ++ lib.optionals pkgs.stdenv.isLinux [
                  (sandboxBackend pkgs)
                  pkgs.util-linux # setsid for detached-descendant enforcement tests
                  pkgs.xvfb # a display of their own for the desktop tests
                  # Toolchains that the sandbox acceptance test runs.
                  pkgs.python3
                  pkgs.nodejs
                ];

                # Socium's license, then each vendored crate's license texts.
                postInstall = ''
                  doc="$out/share/doc/socium"
                  mkdir -p "$doc"
                  cp ${./LICENSE} "$doc/LICENSE"
                  ${pkgs.python3}/bin/python3 -I ${./nix}/test_third_party_licenses.py
                  ${pkgs.python3}/bin/python3 -I ${./nix}/third-party-licenses.py \
                    ${cargoVendorDir} ${pkgs.spdx-license-list-data.text}/text \
                    > "$doc/THIRD-PARTY-LICENSES"
                '';

                postFixup = ''
                  wrapProgram "$out/bin/socium" \
                    --prefix PATH : "${
                      lib.makeBinPath (
                        [
                          # Without Perl and Python, which take up most of
                          # git's closure and nothing here runs.
                          pkgs.gitMinimal
                          pkgs.ripgrep
                        ]
                        ++ lib.optionals pkgs.stdenv.isLinux [ (sandboxBackend pkgs) ]
                      )
                    }" \
                    --set-default SSL_CERT_FILE "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt" \
                    --set-default NIX_SSL_CERT_FILE "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
                '';
              }
            );
        in
        {
          # What users install. `checked` runs its tests.
          default = package (
            commonArgs
            // {
              inherit cargoArtifacts;
              doCheck = false;
            }
          );
          # The same package without optimization, built only when every test
          # passes in the Nix sandbox.
          checked = package (
            testedArgs
            // {
              cargoArtifacts = craneLib.buildDepsOnly testedArgs;
              # Compile once: this package holds the binary that the tests run.
              # A build apart from them has other features of the dependencies;
              # the evaluation job and `default` are built that way. Crane
              # installs what the log lists, here without the examples.
              buildPhaseCargoCommand = ''
                cargoWithProfile test --no-run --locked --message-format json-render-diagnostics >cargo-test.json
                cargoBuildLog=$(mktemp cargoBuildLogXXXX.json)
                grep -v '"kind":\["example"\]' cargo-test.json >"$cargoBuildLog"
              '';
            }
          );
          deps = cargoArtifacts;
          adrs = adrs pkgs;
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.system}.default}/bin/socium";
        };
      });

      devShells = forAllSystems (
        pkgs:
        let
          lib = pkgs.lib;
          # What the checks need, and so all that CI downloads.
          checkPackages = [
            pkgs.rustc
            pkgs.cargo
            pkgs.clippy
            pkgs.rustfmt
            pkgs.ripgrep
            pkgs.cacert
            pkgs.openssl
            pkgs.pkg-config
          ]
          ++ lib.optionals pkgs.stdenv.isLinux [
            (sandboxBackend pkgs)
            pkgs.util-linux
            pkgs.xvfb
            pkgs.python3
            pkgs.nodejs
          ];
        in
        {
          default = pkgs.mkShell {
            packages = checkPackages ++ [
              pkgs.rust-analyzer
              pkgs.git
              pkgs.nixfmt
              pkgs.pre-commit
              (adrs pkgs)
            ];
          };
          ci = pkgs.mkShell { packages = checkPackages ++ [ pkgs.gitMinimal ]; };
        }
      );
    };
}
