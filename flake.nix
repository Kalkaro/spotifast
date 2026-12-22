{
  description = "Spotify, native and fast";

  nixConfig = {
    extra-substituters = [ "https://kalkaro.cachix.org" ];
    extra-trusted-public-keys = [ "kalkaro.cachix.org-1:bR1it2BZom9Gaaz93DajMvGoa9ceqUbZW/TjhTz0aco=" ];
  };

  inputs = {
    # Keep the lock current. On Linux the window draws through the system's
    # graphics driver, which loads only into a program built with the same or
    # a newer glibc, so a lock older than the user's NixOS fails to open a
    # window (#904).
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # rust-toolchain.toml pins the compiler so local builds and CI agree.
    # This reads that file rather than restating the version here.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
      ...
    }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            }
          )
        );
    in
    {
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            with pkgs;
            [
              (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
              rust-analyzer
              pkg-config
              # libprojectM (MilkDrop) is built from source by CMake, and its
              # bindings by bindgen, which needs libclang.
              cmake
              rustPlatform.bindgenHook
            ]
            ++ lib.optionals stdenv.hostPlatform.isDarwin [
              apple-sdk
            ]
            ++ lib.optionals stdenv.hostPlatform.isLinux [
              mold
              dbus
              alsa-lib
              pipewire
              libxkbcommon
              wayland
              libGL
              libx11
              libxcursor
              libxi
              libxrandr
            ];
          RUSTFLAGS = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux "-C link-arg=-fuse-ld=mold";
          # The GUI dlopens its Wayland, X11 and GL libraries at run time.
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
            pkgs.lib.makeLibraryPath (
              with pkgs;
              [
                dbus
                libxkbcommon
                wayland
                libGL
                libx11
                libxcursor
                libxi
                libxrandr
                # Soloist dlopens libpipewire (native) or libpulse.
                pipewire
                libpulseaudio
              ]
            )
          );
          PIPEWIRE_CONFIG_DIR = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux "${pkgs.pipewire}/share/pipewire";
        };
      });

      packages = forAllSystems (
        pkgs:
        let
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
          runtimeLibs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
            with pkgs;
            [
              dbus
              libxkbcommon
              wayland
              libGL
              libx11
              libxcursor
              libxi
              libxrandr
              # Soloist dlopens libpipewire (native) or libpulse.
              pipewire
              libpulseaudio
            ]
          );
          # Read straight from the lock file, so a dependency update needs
          # no vendor hash. Git dependencies are fetched by their pinned
          # commit, which needs no hash either.
          rawVendor = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };
          # projectm-sys only searches lib, while CMake may otherwise install to lib64.
          # egui's scroll_area fix prevents clipped scrollbars from shifting.
          cargoVendorDir = pkgs.runCommand "spotifast-${version}-vendor-patched" { } ''
            mkdir -p "$out"
            cp -a ${rawVendor}/* "$out/"
            chmod -R u+w "$out"
            sed "s|@vendor@|$out|g; s|${rawVendor}|$out|g; s|directory = \"cargo-vendor-dir\"|directory = \"$out\"|g" "${rawVendor}/.cargo/config.toml" > "$out/config.toml"
            for dir in "$out"/projectm-sys-* "$out"/egui-*; do
              target=$(readlink -f "$dir")
              rm "$dir"
              cp -r "$target" "$dir"
              chmod -R u+w "$dir"
            done
            substituteInPlace "$out"/projectm-sys-*/build.rs \
              --replace-fail \
              '.define("BUILD_SHARED_LIBS", build_shared_libs)' \
              '.define("CMAKE_INSTALL_LIBDIR", "lib").define("BUILD_SHARED_LIBS", build_shared_libs)'
            substituteInPlace "$out"/egui-*/src/containers/scroll_area.rs \
              --replace-fail \
              'if ui.clip_rect().max[1 - d] - outer_margin < max_cross {' \
              'if outer_rect.intersect(ui.clip_rect()).is_positive() && ui.clip_rect().max[1 - d] - outer_margin < max_cross {'
          '';
          commonArgs = {
            pname = "spotifast";
            inherit version cargoVendorDir;
            src = self;
            strictDeps = true;
            # Fork patches intentionally change UI behaviours that upstream's UI tests pin.
            doCheck = false;
            dontUseCmakeConfigure = true;
            CARGO_PROFILE_RELEASE_LTO = "off";
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16";
            RUSTFLAGS = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux "-C link-arg=-fuse-ld=mold";

            nativeBuildInputs =
              with pkgs;
              [
                pkg-config
                # libprojectM (MilkDrop) is built from source by CMake, and
                # its bindings by bindgen, which needs libclang.
                cmake
                rustPlatform.bindgenHook
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ makeWrapper mold ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
                rcodesign
                icnsify
              ];
            buildInputs =
              pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
                with pkgs;
                [
                  alsa-lib
                  libpulseaudio
                  pipewire
                  # libprojectM links OpenGL directly and its GL loader needs
                  # X11 headers while it is built.
                  libGL
                  libx11
                ]
              )
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk ];
          };
          # Cached across src/ edits: only rebuilds when Cargo.toml / Cargo.lock change.
          cargoArtifacts = craneLib.buildDepsOnly (
            commonArgs
            // {
              pname = "spotifast-deps";
              cargoCheckCommand = "true";
            }
          );
          spotifast = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              preBuild = ''
                rm -f target/release/deps/*projectm_sys*
              '';
              # The GUI dlopens its Wayland, X11 and GL libraries at run time.
              postFixup =
                pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                  wrapProgram $out/bin/spotifast \
                    --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath runtimeLibs} \
                    --set-default PIPEWIRE_CONFIG_DIR ${pkgs.pipewire}/share/pipewire
                ''
                + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
                  rcodesign sign "$out/Applications/Spotifast.app"
                '';

              postInstall =
                pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                  install -Dm644 packaging/applications/spotifast.desktop \
                    $out/share/applications/spotifast.desktop
                  install -Dm644 packaging/icons/spotifast.svg \
                    $out/share/icons/hicolor/scalable/apps/spotifast.svg
                  install -Dm644 contrib/omarchy/spotifast.json.tpl \
                    $out/share/spotifast/omarchy/spotifast.json.tpl
                  install -Dm755 contrib/omarchy/spotifast-theme \
                    $out/share/spotifast/omarchy/spotifast-theme
                ''
                + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
                  app="$out/Applications/Spotifast.app/Contents"
                  mkdir -p "$app/MacOS" "$app/Resources"
                  executable=Spotifast
                  identifier=rocks.spotifast.Spotifast
                  cp "$out/bin/spotifast" "$app/MacOS/$executable"
                  icnsify packaging/macos/icon-1024.png -o "$app/Resources/spotifast.icns"
                  substitute packaging/macos/Info.plist "$app/Info.plist" \
                    --replace-fail __VERSION__ "${version}" \
                    --replace-fail __BUILD__ "${pkgs.lib.head (pkgs.lib.splitString "-" version)}" \
                    --replace-fail __EXECUTABLE__ "$executable" \
                    --replace-fail __IDENTIFIER__ "$identifier"
                '';

              meta = {
                description = "Fast native Spotify client with local playback and Spotify Connect";
                homepage = "https://spotifast.rocks";
                license = pkgs.lib.licenses.mit;
                mainProgram = "spotifast";
              };
            }
          );

        in
        {
          default = spotifast;
          inherit spotifast;
          spotifast-deps = cargoArtifacts;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
          spotifast-app = spotifast;
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);
    };
}
