{
  description = "Viewport — a Wayland compositor whose shell is rendered by a web engine";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # The cargo build, so the dependency graph is compiled once and reused.
    #
    # An inputless library flake — it imports its callers' `pkgs` rather than
    # carrying its own nixpkgs — so there is nothing to `follows`: it builds
    # against the same revision every other path here does. What it buys is
    # `buildDepsOnly`, whose source is only the lock file and the trimmed
    # manifests; editing a `.rs` file cannot invalidate that derivation, so
    # smithay, this renderer and the rest of the graph stay in the store from
    # one build to the next. Only `Cargo.lock`, a `Cargo.toml` or a native
    # input moving rebuilds the dependencies — which is the one time they
    # should be.
    crane.url = "github:ipetkov/crane";
    # For one thing only: `-Zsanitizer=address` is nightly-gated and nixpkgs
    # ships a stable rustc. Everything else builds with the pinned stable
    # toolchain; see `devShells.asan`.
    #
    # Following our nixpkgs so this adds a toolchain and not a second package
    # set — in particular it must not move the nixpkgs revision, because that
    # revision is what every prebuilt path in this flake substitutes against.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, crane, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        # The cargo builder. `mkLib` takes this `pkgs` — the same stable
        # toolchain every substituted path here is built against — so the
        # conversion does not move the compiler out from under anything.
        craneLib = crane.mkLib pkgs;

        # A second package set, for the toolchain and nothing else.
        #
        # Deliberately not an overlay on `pkgs`. That would put a different
        # rustc in front of every derivation that uses one — mesa builds Rust
        # components — which changes the WPE WebKit closure, and that closure
        # is a WebKit build. Everything except `devShells.asan` continues to
        # evaluate against the untouched `pkgs`.
        nightly =
          (import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          }).rust-bin.nightly.latest;

        # ------------------------------------------------------------------
        # WPE WebKit.
        #
        # nixpkgs has `libwpe` and `libwpe-fdo`, but those are only the backend
        # ABI and one implementation of it — neither contains a WebKit engine
        # (`nm -D libWPEBackend-fdo-1.0.so | grep -c webkit` == 0). There is no
        # `wpewebkit` attribute in nixpkgs at all.
        #
        # The `webkitgtk` tarball cannot be reused with -DPORT=WPE either: it
        # ships the GTK port only (no Source/WebKit/UIProcess/API/wpe, no
        # Source/cmake/OptionsWPE.cmake). WPE is a separate upstream release.
        #
        # So: same WebKit base version as nixpkgs' webkitgtk (2.54.3), but the
        # WPE tarball, and we inherit nixpkgs' dependency closure rather than
        # re-deriving ~40 buildInputs by hand.
        #
        # The version is pinned by hand below (nixpkgs has no wpewebkit to
        # inherit it from), so a nixpkgs bump of webkitgtk would silently
        # strand this backend on the old WebKit — same hazard the CEF line
        # guard below exists for. `assertMsg` returns a Bool, not a value, so
        # it guards the version assert-style as the CEF guard does; the
        # bubblewrap-patch guard further down applies to its filtered list.
        #
        # We build with ENABLE_WPE_PLATFORM=ON, which selects WPE_API_VERSION
        # 2.0 and gives us WPEDisplay/WPEView subclassing plus WPEBufferDMABuf.
        # That drops libwpe and libwpe-fdo from the graph entirely.
        # ------------------------------------------------------------------
        wpewebkitVersion = "2.54.3";
        wpewebkit = assert pkgs.lib.assertMsg
          (wpewebkitVersion == pkgs.webkitgtk_6_0.version)
          "wpewebkit pins WebKit ${wpewebkitVersion}, but nixpkgs' webkitgtk is ${pkgs.webkitgtk_6_0.version}: the WPE backend would silently stay on an old WebKit while every other backend tracks nixpkgs. Bump wpewebkitVersion (name, version, src url, and the tarball hash) together with nixpkgs, or pin nixpkgs.";
        (pkgs.webkitgtk_6_0.overrideAttrs (old: {
          # nixpkgs sets `name` directly (with an +abi= suffix), and `name`
          # wins over pname/version — so it has to be overridden explicitly or
          # the store path still claims to be webkitgtk.
          name = "wpewebkit-${wpewebkitVersion}";
          pname = "wpewebkit";
          version = wpewebkitVersion;

          # nixpkgs declares a devdoc output, populated by gi-docgen under
          # ENABLE_DOCUMENTATION. We build with documentation off, so nothing
          # ever creates that path and Nix fails the derivation at the very end
          # — after a full WebKit compile. Drop the output instead.
          #
          # "debug" is deliberately absent: separateDebugInfo appends it, and
          # naming it here too is a duplicate-output eval error.
          outputs = [ "out" "dev" ];

          src = pkgs.fetchurl {
            url = "https://wpewebkit.org/releases/wpewebkit-${wpewebkitVersion}.tar.xz";
            hash = "sha256-eHr9Mq4j6sBhYhRlOQ9EpGLodKnrq6C2VSHXI3+opeQ=";
          };

          # Most of nixpkgs' webkitgtk patches target the GTK port's layout,
          # but fix-bubblewrap-paths.patch does not: it teaches WebKit's
          # sandbox launcher to bind-mount Nix store paths into the bwrap
          # namespace. Without it the web process dies at startup with
          #   bwrap: execvp .../xdg-dbus-proxy: No such file or directory
          # even though the path exists — bwrap simply cannot see it. The file
          # it patches, UIProcess/Launcher/glib/BubblewrapLauncher.cpp, is
          # shared glib code and is present in the WPE tarball too.
          # If nixpkgs renames/removes that patch this filter yields []: the
          # derivation still builds and the sandbox failure above returns at run
          # time with no eval signal, so refuse evaluation instead.
          patches =
            let
              filtered = builtins.filter
                (p: builtins.match ".*fix-bubblewrap-paths.*" (toString p) != null)
                (old.patches or [ ]);
              # `lib.assertMsg` is `pred || throw msg` — a Bool, not a
              # pass-through (that is `lib.assert`) — so applying it to
              # `filtered` tried to call a Bool and every forced evaluation
              # of this package failed. Guard it, then return the list.
            in
            assert pkgs.lib.assertMsg (builtins.length filtered == 1)
              "wpewebkit: expected exactly one fix-bubblewrap-paths patch in nixpkgs' webkitgtk patches, found ${toString (builtins.length filtered)}; nixpkgs patch list: ${pkgs.lib.concatMapStringsSep ", " toString (old.patches or [ ])}";
            filtered;

          # Likewise, GTK-specific postPatch fixups do not apply here.
          postPatch = ''
            patchShebangs .
          '';

          buildInputs = old.buildInputs or [ ] ++ (with pkgs; [
            libdrm
            mesa
            libglvnd
            libxkbcommon
            libinput
            udev
            wayland
            wayland-protocols
          ]);

          nativeBuildInputs = old.nativeBuildInputs or [ ] ++ (with pkgs; [
            wayland-scanner
          ]);

          cmakeFlags = [
            "-DPORT=WPE"

            # WPEPlatform: the modern backend API. Implies WPE_API_VERSION=2.0,
            # so pkg-config names are wpe-webkit-2.0 / wpe-platform-2.0 and the
            # shared object is libWPEWebKit-2.0.so.
            "-DENABLE_WPE_PLATFORM=ON"
            "-DENABLE_WPE_LEGACY_API=OFF"

            # OptionsWPE.cmake declares:
            #   WEBKIT_OPTION_CONFLICT(ENABLE_WPE_PLATFORM ENABLE_WPE_1_1_API)
            # and requires at least one of WPE_PLATFORM / WPE_LEGACY_API.
            "-DENABLE_WPE_1_1_API=OFF"

            # We supply our own WPEDisplay, so the bundled platform backends are
            # dead weight — except headless, which is handy for `--headless`
            # smoke tests without a seat.
            "-DENABLE_WPE_PLATFORM_DRM=OFF"
            "-DENABLE_WPE_PLATFORM_WAYLAND=OFF"
            "-DENABLE_WPE_PLATFORM_HEADLESS=ON"
            "-DUSE_GBM=ON"

            "-DENABLE_INTROSPECTION=OFF"
            "-DENABLE_DOCUMENTATION=OFF"
            "-DENABLE_MINIBROWSER=OFF"
            "-DENABLE_WEBDRIVER=OFF"
            "-DENABLE_JOURNALD_LOG=OFF"
            "-DCMAKE_BUILD_TYPE=Release"

            # Assigning cmakeFlags replaces nixpkgs' list wholesale, which
            # would silently drop the sandbox helper paths and leave the web
            # process unable to launch. Put them back.
            "-DBWRAP_EXECUTABLE=${pkgs.bubblewrap}/bin/bwrap"
            "-DDBUS_PROXY_EXECUTABLE=${pkgs.xdg-dbus-proxy}/bin/xdg-dbus-proxy"
          ];

          meta = old.meta or { } // {
            description = "WPE WebKit — WebKit port for embedded, WPEPlatform API";
            homepage = "https://wpewebkit.org/";
          };
        }));

        nativeDeps = with pkgs; [
          meson
          ninja
          pkg-config
          wayland-scanner
          # The Vulkan renderer's shaders are committed as SPIR-V, so this is
          # only needed to change one — but without it in the shell there is no
          # way to, and the .spv and the .frag drift apart silently.
          glslang
        ];

        # What the compositor links and dlopens.
        #
        # Four entries left with the C tree and are worth naming so they do not
        # come back: `wlroots` and `pixman` were its renderer, `libxcb-wm` was
        # there because wlroots' xwayland.h wants the xcb-ewmh headers, and
        # `json-glib` was its IPC parser — the Rust one is serde, in
        # `crates/viewport-ipc`. Nothing under `crates/` references any of them
        # outside comments about what the C build did.
        runtimeDeps = with pkgs; [
          wayland
          wayland-protocols
          libxkbcommon
          libdrm
          mesa
          libglvnd
          udev
          libinput
          seatd
          # Not linked — spawned. Smithay's X11Wm runs the real Xwayland
          # binary, so it has to be on PATH for X11 clients to connect.
          xwayland
          # glib and the engine go together: the WPE shim in
          # crates/viewport-web/shim is C against GObject.
          glib
          wpewebkit
          # The screencast portal's transport.
          pipewire
        ];

        # The same list without WPE WebKit.
        #
        # One engine of the four is a WebKit build: four hours, tens of
        # gigabytes, and no binary cache has it, because `wpewebkit` is packaged
        # by nobody. Entering the shell is not asking for that, so the shell you
        # get by typing `nix develop` must not name it — the cost belongs to
        # `nix develop .#wpe`, which is the shell for working on that backend.
        #
        # The other three are unaffected: CEF and the GTK shell are prebuilt in
        # cache.nixos.org and stay in the default shell, below.
        runtimeDepsWithoutEngine = builtins.filter (dep: dep != wpewebkit) runtimeDeps;

        # The engines that cost a download rather than a compile.
        #
        # `.#chromium` is the default package, `.#webkitgtk` is the one for a
        # machine short of memory and `.#servoshell` the one that spends the
        # least on the engine, so a shell that cannot build them is not a
        # workstation shell. All of them substitute in seconds.
        prebuiltEngines = with pkgs; [
          # crates/viewport-shell-gtk links these directly.
          gtk4
          webkitgtk_6_0
          # `libcef_dll_wrapper` is C++ from the CEF distribution's own source;
          # the engine beside it is a blob. `CEF_PATH` below is what stops
          # `cef-dll-sys` trying to download a copy of its own.
          cmake
          ninja
        ];

        # ------------------------------------------------------------------
        # CEF, in the layout the Rust bindings expect.
        #
        # nixpkgs ships the distribution as it comes: `Release/` holds the
        # engine, `Resources/` holds the .pak files and locales. `cef-dll-sys`
        # wants what its own downloader produces, which is those two flattened
        # into one directory beside `include/`, `libcef_dll/`, `cmake/` and
        # `CMakeLists.txt` — point it at the unflattened tree and it fails on a
        # missing `locales`.
        #
        # `archive.json` is what stops the build script downloading a CEF of
        # its own, which a sandbox forbids. Three fields, and the only one that
        # is read is `name`: the version is parsed out of it and accepted if it
        # is not *newer* than the version the crate wants, so 151.3.16 satisfies
        # a crate built against 151.3.24.
        #
        # That tolerance is patch skew only, and the crate has to stay on the
        # same CEF line as the engine. The pre-generated bindings bake in
        # `CEF_API_VERSION_LAST`, and the first `api_hash` call declares that
        # number to libcef: a crate a minor version ahead of the engine (152's
        # 15200 against a 151 library) has it refused — "Request for
        # unsupported CEF API version" — and every CEF call after it dies on
        # version -1. The manifest's `cef` must track `pkgs.cef-binary`.
        #
        # Symlinks rather than copies: this is 1.3 GB of engine, and nothing in
        # the build writes to it.
        # ------------------------------------------------------------------
        # The upstream archive name, taken from nixpkgs' own source URL
        # rather than spelled out: its basename sans `.tar.bz2` carries the
        # CEF version, the Chromium version and the platform token
        # (`linux64` / `linuxarm64`) for this system. Spelling the token --
        # or the Chromium release -- out hardcodes x86_64 under
        # `eachDefaultSystem`, so an aarch64 evaluation would name an
        # x86_64 archive the arm engine is not.
        cefArchiveName = pkgs.lib.removeSuffix ".tar.bz2"
          (builtins.baseNameOf pkgs.cef-binary.src.url);

        cefDistribution = pkgs.runCommand "cef-flat-${pkgs.cef-binary.version}" { } ''
          mkdir -p $out
          for entry in ${pkgs.cef-binary}/Release/* ${pkgs.cef-binary}/Resources/*; do
            ln -s "$entry" "$out/$(basename "$entry")"
          done
          for entry in include libcef_dll cmake; do
            ln -s ${pkgs.cef-binary}/$entry $out/$entry
          done
          cp ${pkgs.cef-binary}/CMakeLists.txt ${pkgs.cef-binary}/CREDITS.html $out/
          cat > $out/archive.json <<'JSON'
          {
            "type": "minimal",
            "name": "${cefArchiveName}",
            "sha1": "0000000000000000000000000000000000000000"
          }
          JSON
        '';

        # The CEF line the crate pins, read from its manifest, and the guard
        # that refuses an evaluation where it differs from the engine's.
        #
        # The rule is argued in the archive.json comment above; this is the
        # only place that can enforce it. The archive name is a patch-skew
        # tolerance, so a crate bumped onto 152 still builds against the 151
        # library — 151.3.16 is "not newer" than 152 — and then has its
        # `CEF_API_VERSION_LAST` refused by `api_hash` at run time, where no
        # gate can see it. Comparing the major line is exactly the API version
        # that gets declared, so a mismatch fails evaluation, and the message
        # names both halves to move.
        # Parsed as TOML (as the workspace version below already is), so the
        # manifest may spell the dependency as a plain string, an inline
        # table in any key order, or a `[dependencies.cef]` table -- picking
        # the first quoted string on a `cef = ` line reads whichever string
        # happens to come first, which is only the version while `version`
        # is written first.
        cefCrateLine =
          let
            cefDep = (builtins.fromTOML
              (builtins.readFile ./crates/viewport-shell-cef/Cargo.toml)).dependencies.cef;
          in if builtins.isString cefDep then cefDep else cefDep.version;
        cefLineMatches = crateVersion: engineVersion:
          pkgs.lib.versions.major crateVersion
          == pkgs.lib.versions.major engineVersion;

        # The shell process for the cef backend.
        #
        # Its own derivation because the crate is outside the workspace — it
        # does not build without `CEF_PATH` — so it has its own lock file and
        # cannot be a `-p` of the compositor's build.
        #
        # `libcef_dll_wrapper` is compiled by `cef-dll-sys` (a crates.io
        # dependency of `cef`), not by a build.rs in `viewport-shell-cef`
        # itself — so `buildDepsOnly` caches the CMake/Ninja wrapper build
        # across edits to `viewport-shell-cef`, `viewport-ipc` and
        # `viewport-shell-bridge`.
        cefSrc = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./crates/viewport-shell-cef/Cargo.lock
            (craneLib.fileset.commonCargoSources ./crates/viewport-ipc)
            (craneLib.fileset.commonCargoSources ./crates/viewport-shell-bridge)
            (craneLib.fileset.commonCargoSources ./crates/viewport-shell-cef)
          ];
        };

        cefCommonArgs = {
          pname = "viewport-shell-cef";
          version = "0.13.0";

          # What nixpkgs' buildRustPackage gave by default, and what the
          # compositor packages are pinned to: an optimized binary.
          CARGO_PROFILE = "release";

          # `sourceRoot` rather than a subdirectory build, because the lock
          # file that names the vendored dependencies is this crate's own,
          # being outside the workspace — and `viewport-ipc` and
          # `viewport-shell-bridge` inherit their version and dependencies
          # from the root manifest above them.
          src = cefSrc;
          sourceRoot = "source/crates/viewport-shell-cef";
          cargoLock = ./crates/viewport-shell-cef/Cargo.lock;
          cargoVendorDir = craneLib.vendorCargoDeps {
            cargoLock = ./crates/viewport-shell-cef/Cargo.lock;
          };

          CEF_PATH = cefDistribution;

          nativeBuildInputs = with pkgs; [
            pkg-config
            # `libcef_dll_wrapper` is C++ built from the distribution's own
            # source. The engine beside it is a prebuilt blob and is not
            # compiled by anything here.
            cmake
            ninja
          ];

          # Both setup hooks take over phases they should not here: the build
          # script drives cmake and ninja itself, from inside cargo, and the
          # source root this builds from has no CMakeLists.txt or build.ninja
          # of its own. Left on, ninja's hook fails the build phase with
          # "loading 'build.ninja': No such file or directory", which names the
          # tool rather than the hook.
          dontUseCmakeConfigure = true;
          dontUseNinjaBuild = true;
          dontUseNinjaInstall = true;
          dontUseNinjaCheck = true;

          buildInputs = with pkgs; [ nss nspr at-spi2-atk cups libdrm libxkbcommon mesa ];
        };

        viewport-shell-cef-deps =
          assert pkgs.lib.assertMsg
            (cefLineMatches cefCrateLine pkgs.cef-binary.version)
            "viewport-shell-cef pins cef ${cefCrateLine}, but nixpkgs' cef-binary is ${pkgs.cef-binary.version}: the crate's CEF_API_VERSION_LAST (its major line times 100) would be refused at run time. Move the crate and the engine together.";
          craneLib.buildDepsOnly (cefCommonArgs // {
            # `doCheck = false` avoids building test-only artifacts during the
            # dep layer; the package build below runs the crate's 7 unit tests.
            doCheck = false;
          });

        viewport-shell-cef = craneLib.buildPackage (cefCommonArgs // {
          cargoArtifacts = viewport-shell-cef-deps;

          nativeBuildInputs = cefCommonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];

          # The seven unit tests in this crate's `tests` module need no engine
          # and no display: they exercise `bookkeeping_event` and
          # `DocumentGuard` only, which is plain bookkeeping over JSON. Nothing
          # else in the tree runs them — the root workspace excludes this crate
          # — and they link against `libcef` rather than starting it, so the
          # sandbox that built the package above can run them.
          doCheck = true;

          # The build script copies the engine and its resources next to the
          # binary, which for a nix build is the target directory rather than
          # anywhere that survives. They are taken from the flattened tree
          # instead, and the binary is pointed at them.
          postInstall = ''
            mkdir -p $out/lib/viewport-cef
            for entry in ${cefDistribution}/*; do
              case "$(basename "$entry")" in
                include|libcef_dll|cmake|CMakeLists.txt|CREDITS.html|archive.json) ;;
                *) ln -s "$entry" $out/lib/viewport-cef/ ;;
              esac
            done
            wrapProgram $out/bin/viewport-shell-cef \
              --prefix LD_LIBRARY_PATH : $out/lib/viewport-cef
          '';

          meta = with pkgs.lib; {
            description = "The Viewport shell, rendered by Chromium embedded through CEF";
            platforms = platforms.linux;
            mainProgram = "viewport-shell-cef";
          };
        });

        # ------------------------------------------------------------------
        # Workspace vendoring, source filtering, and split Crane layers.
        #
        # Two git dependencies — a fork of smithay for the tearing-control
        # patch, and the Vulkan renderer, which is a repository of its own
        # rather than a crate in this workspace. Neither has a crates.io
        # hash to check against, so their contents are pinned here instead;
        # both have to be updated whenever the revision in Cargo.toml is.
        # The build fails loudly on a stale one, quoting the hash it got.
        #
        # The keys are the whole `source` string from Cargo.lock, not the
        # `name-version` that buildRustPackage's cargoLock used. That is what
        # crane looks the hash up by (lib/vendorGitDeps.nix); a key it cannot
        # match does not fail the build — it quietly drops to an unchecked
        # fetchGit and emits only an evaluation warning, which is how this
        # pairing went dead during the crane migration and vendored smithay
        # contents that no hash stood behind.
        #
        # Computed once and shared across every workspace derivation below.
        # ------------------------------------------------------------------
        workspaceVersion =
          (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

        cargoVendorDir = craneLib.vendorCargoDeps {
          cargoLock = ./Cargo.lock;
          outputHashes = {
            "git+https://github.com/codebam/smithay.git?rev=7ef1e52958daa075c7225f3d1e4080a9cbab6a06#7ef1e52958daa075c7225f3d1e4080a9cbab6a06" = "sha256-X30DPheIFNjk7GF05Puc7CwAyoof4S/FGnL+h7dGSWU=";
            "git+https://github.com/codebam/viewport-vulkan.git?rev=f3a9ae007b5f4656f56eada444e2ee1b80d46620#f3a9ae007b5f4656f56eada444e2ee1b80d46620" = "sha256-74G7wEKVXOo5JGEx2l+Yv3h5yOURTIDrFW3gonXedyU=";
          };
        };

        # Only the workspace manifests and lockfile: edits to `.rs`, `data/`,
        # `docs/`, `tests/`, or `nix/` never invalidate `dummyWorkspace` or
        # any `buildDepsOnly` layer built from it.
        workspaceManifests = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./crates/viewport/Cargo.toml
            ./crates/viewport-ipc/Cargo.toml
            ./crates/viewport-shell-bridge/Cargo.toml
            ./crates/viewport-shell-chromium/Cargo.toml
            ./crates/viewport-shell-gtk/Cargo.toml
            ./crates/viewport-shell-servoshell/Cargo.toml
            ./crates/viewport-web/Cargo.toml
          ];
        };

        dummyWorkspace = craneLib.mkDummySrc {
          src = workspaceManifests;
        };

        # Overlay only the real sources of `crates` (plus any `extraFiles`)
        # onto `dummyWorkspace`. Cargo still sees a valid workspace manifest,
        # while editing an unrelated crate (or `data/shell`, `docs/`, etc.)
        # never invalidates this derivation.
        mkCrateSrc = name: crates: extraFiles:
          let
            rootPrefix = "${toString ./.}/";
            relPaths = map (p: pkgs.lib.removePrefix rootPrefix (toString p)) (crates ++ extraFiles);
            realSrc = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions (
                [ ./Cargo.toml ./Cargo.lock ]
                ++ map (c: craneLib.fileset.commonCargoSources c) crates
                ++ extraFiles
              );
            };
          in
          pkgs.runCommand "viewport-src-${name}" { } ''
            cp -r ${dummyWorkspace} $out
            chmod -R u+w $out
            for rel in ${pkgs.lib.concatStringsSep " " relPaths}; do
              rm -rf "$out/$rel"
              mkdir -p "$(dirname "$out/$rel")"
              cp -r "${realSrc}/$rel" "$out/$rel"
            done
          '';

        # Tier 1: pure-Rust workspace base (`viewport-ipc` +
        # `viewport-shell-bridge`) with zero native dependencies. Shared by
        # the pure-Rust out-of-process shells so `serde`, `serde_json`,
        # `thiserror`, `anyhow`, and `tracing` compile once.
        baseDeps = craneLib.buildDepsOnly {
          pname = "viewport-base";
          version = workspaceVersion;
          dummySrc = dummyWorkspace;
          inherit cargoVendorDir;
          strictDeps = true;
          CARGO_PROFILE = "release";
          cargoCheckExtraArgs = "-p viewport-ipc -p viewport-shell-bridge";
          cargoBuildExtraArgs = "-p viewport-ipc -p viewport-shell-bridge";
          doCheck = false;
        };

        # Out-of-process shells: each built as its own Crane derivation with
        # only the native libraries that crate actually links. When
        # `baseArtifacts` is provided, we layer on top of it via `cargoBuild`
        # (since `buildDepsOnly` forces `cargoArtifacts = null`) so shared
        # pure-Rust deps (`serde`, `tracing`, `anyhow`, `thiserror`) are never
        # compiled twice.
        mkShellCrate = { name, nativeBuildInputs ? [ ], buildInputs ? [ ], baseArtifacts ? null, extraSrcFiles ? [ ] }:
          let
            targetArgs = "-p ${name}";
            deps =
              if baseArtifacts != null then
                craneLib.cargoBuild {
                  pname = "${name}-deps";
                  version = workspaceVersion;
                  src = dummyWorkspace;
                  cargoArtifacts = baseArtifacts;
                  inherit cargoVendorDir nativeBuildInputs buildInputs;
                  strictDeps = true;
                  CARGO_PROFILE = "release";
                  cargoExtraArgs = targetArgs;
                  doInstallCargoArtifacts = true;
                  doCheck = false;
                }
              else
                craneLib.buildDepsOnly {
                  pname = name;
                  version = workspaceVersion;
                  dummySrc = dummyWorkspace;
                  inherit cargoVendorDir nativeBuildInputs buildInputs;
                  strictDeps = true;
                  CARGO_PROFILE = "release";
                  cargoCheckExtraArgs = targetArgs;
                  cargoBuildExtraArgs = targetArgs;
                  doCheck = false;
                };
          in
          craneLib.buildPackage {
            pname = name;
            version = workspaceVersion;
            src = mkCrateSrc name [
              ./crates/viewport-ipc
              ./crates/viewport-shell-bridge
              ./crates/${name}
            ] extraSrcFiles;
            inherit cargoVendorDir nativeBuildInputs buildInputs;
            cargoArtifacts = deps;
            strictDeps = true;
            CARGO_PROFILE = "release";
            cargoBuildExtraArgs = targetArgs;
            doCheck = false;
          };

        viewport-shell-chromium = mkShellCrate {
          name = "viewport-shell-chromium";
          baseArtifacts = baseDeps;
        };

        viewport-shell-servoshell = mkShellCrate {
          name = "viewport-shell-servoshell";
          baseArtifacts = baseDeps;
        };

        viewport-shell-gtk = mkShellCrate {
          name = "viewport-shell-gtk";
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ gtk4 webkitgtk_6_0 ];
          # `main.rs` embeds the fallback page at compile time
          # (`include_str!("../../../data/fallback.html")`), so it must be in
          # this crate's source tree — the crate-only source overlay would
          # otherwise not contain it and the packaged build fails where a
          # checkout build passes, so the build cannot find it.
          extraSrcFiles = [ ./data/fallback.html ];
        };

        # Compositor compile-time dependencies ONLY — no runtime-only tools
        # (`xwayland`), no wrapper hooks (`makeWrapper`, `wrapGAppsHook4`),
        # and no GTK/WebKitGTK/WPE libraries on the non-WPE build.
        compositorNativeBuildInputs = with pkgs; [
          pkg-config
          rustPlatform.bindgenHook
          wayland-scanner
        ];

        compositorBuildInputs = with pkgs; [
          wayland
          wayland-protocols
          libxkbcommon
          libdrm
          mesa
          libglvnd
          udev
          libinput
          seatd
          pipewire
          vulkan-loader
          vulkan-headers
          libgbm
        ];

        # The compositor binary, built ONCE for all out-of-process backends
        # (`chromium`, `webkitgtk`, `cef`, `servoshell`) and separately only
        # when `--features wpe` links the in-process WPE WebKit shim.
        mkCompositorBin = { withWpe ? false }:
          let
            suffix = pkgs.lib.optionalString withWpe "-wpe";
            targetArgs = "-p viewport" + pkgs.lib.optionalString withWpe " --features wpe";
            buildInputs = compositorBuildInputs
              ++ pkgs.lib.optionals withWpe [ pkgs.glib wpewebkit ];
            deps = craneLib.buildDepsOnly {
              pname = "viewport-bin${suffix}";
              version = workspaceVersion;
              dummySrc = dummyWorkspace;
              inherit cargoVendorDir buildInputs;
              nativeBuildInputs = compositorNativeBuildInputs;
              strictDeps = true;
              CARGO_PROFILE = "release";
              cargoCheckExtraArgs = targetArgs;
              cargoBuildExtraArgs = targetArgs;
              doCheck = false;
            };
          in
          craneLib.buildPackage {
            pname = "viewport-bin${suffix}";
            version = workspaceVersion;
            src = mkCrateSrc "viewport${suffix}" [
              ./crates/viewport-ipc
              ./crates/viewport-web
              ./crates/viewport
            ] (pkgs.lib.optionals withWpe [ ./crates/viewport-web/shim ]);
            inherit cargoVendorDir buildInputs;
            nativeBuildInputs = compositorNativeBuildInputs;
            cargoArtifacts = deps;
            strictDeps = true;
            CARGO_PROFILE = "release";
            cargoBuildExtraArgs = targetArgs;
            # The suite needs a GPU for the renderer tests and a socket for the
            # compositor ones; the sandbox has neither. The `rust` job in
            # .github/workflows/ci.yml runs `cargo test --workspace` outside the
            # sandbox, which is what covers this.
            doCheck = false;
          };

        viewport-bin = mkCompositorBin { withWpe = false; };
        viewport-bin-wpe = mkCompositorBin { withWpe = true; };

        # Pure-data assets shared by every packaged backend; editing JS/CSS,
        # portal metadata, systemd units, or manpages only re-runs the tiny
        # assembly derivation below and never recompiles Rust.
        viewportAssets = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [
            ./data/shell
            ./data/portal-share/xdg-desktop-portal/portals/viewport.portal
            ./data/systemd/user/viewport-session.target
            ./data/fallback.html
            ./data/config.example.json
            ./docs/viewport.1
          ];
        };

        # The compositor, as a function of which engine draws its shell.
        #
        # The difference between them is almost entirely a packaging one — see
        # `crates/viewport/src/shell_backend.rs`:
        #
        #   wpe        the engine in-process. `wpewebkit` above, which is a
        #              four-hour build no binary cache has.
        #   webkitgtk  the same WebKit as a separate process and an ordinary
        #              Wayland client, from the prebuilt nixpkgs package.
        #   chromium   Blink, in a browser this does not link at all: the shell
        #              process starts one and drives it over the DevTools
        #              protocol, so the engine is a runtime dependency rather
        #              than a build one.
        #   cef        the same Blink, embedded from nixpkgs' prebuilt libcef.
        #   servoshell Servo, in nixpkgs' `servo` package — which is a browser,
        #              `servoshell`, started as a child and spoken to through a
        #              user script. Compiles no Servo, exactly as `chromium`
        #              compiles no Blink.
        #
        # There is no `servo` package here, and that is the point of the
        # `servo` backend rather than an omission from it: Servo is a cargo
        # source dependency, so packaging the embedded shell would mean
        # building the engine inside every evaluation of this flake that
        # touched it. `crates/viewport-shell-servo` is built by hand, once, in
        # `nix develop` — which already carries Servo's own recipe. See
        # docs/shell-backends.md.
        #
        # Every backend but `wpe` adds a second binary to bin/, which the
        # compositor finds beside itself and starts. All of them install a
        # binary called `viewport`, so a system installs one of them.
        # `chromiumBin` names the browser the `chromium` backend drives, as
        # the path to its executable; unset is nixpkgs' `chromium`, the engine
        # the package names by default. That backend links no engine, so any
        # Chromium-family browser answers — Google Chrome is the same Blink
        # and the same DevTools protocol. Every other backend ignores it.
        #
        # This derivation is pure assembly/wrapping over the prebuilt
        # `viewport-bin` and `viewport-shell-*` binaries: changing `chromiumBin`,
        # `data/shell`, or wrapper flags never recompiles any Rust crate.
        mkViewport = pkgs.lib.makeOverridable ({ shellBackend, chromiumBin ? null }:
          let
            compositorBin = if shellBackend == "wpe" then viewport-bin-wpe else viewport-bin;
          in
          pkgs.stdenvNoCC.mkDerivation {
          # Named for the engine, like the attribute is. Both produce a binary
          # called `viewport`; the store path is the only thing that says which
          # of them a running compositor came from.
          pname = "viewport-${shellBackend}";
          version = "0.13.0";

          dontUnpack = true;
          dontConfigure = true;
          dontBuild = true;

          nativeBuildInputs = [ pkgs.makeWrapper ]
            ++ pkgs.lib.optionals (shellBackend == "webkitgtk") [
              # A GTK program needs its GSettings schemas and GIO modules named
              # in the environment or it aborts at startup rather than starting
              # without them.
              pkgs.wrapGAppsHook4
            ];

          buildInputs = pkgs.lib.optionals (shellBackend == "webkitgtk") (with pkgs; [
            gtk4
            webkitgtk_6_0
            # WebKit refuses a `file://` page whose type it cannot work out,
            # and it works it out from the shared MIME database. Without this
            # the shell loads "successfully" and the desktop is empty.
            shared-mime-info
            gsettings-desktop-schemas
          ]);

          # This package wraps `viewport` itself, and two wrappers around one
          # binary is one too many. The hook's arguments are applied by hand
          # below, to the binary that actually needs them.
          dontWrapGApps = true;

          # The renderer, gbm and EGL are opened by name at run time rather
          # than linked, so the closure has to carry them and the loader has to
          # be told where they are. Getting this wrong produces "Failed to load
          # the Vulkan library", which says nothing about the cause. The
          # built-in lock screen opens libpam the same way (see
          # crates/viewport/src/lock.rs), and a NixOS loader has no global
          # library directory to find it in: without pam here every password
          # is refused with "libpam.so.0 could not be loaded".
          # The shell itself, and the page it falls back to. Without them an
          # installed compositor has nothing to load: the default URL resolves
          # beside the binary, and a session started from a login shell has no
          # source tree under it.
          installPhase = ''
            runHook preInstall

            mkdir -p $out/bin
            # Copy rather than symlink `viewport` before wrapping: the
            # compositor resolves sibling shell binaries and `../share/viewport`
            # relative to `std::env::current_exe()` (`/proc/self/exe`), which
            # must live in `$out/bin/`.
            cp ${compositorBin}/bin/viewport $out/bin/viewport

            mkdir -p $out/share/viewport
            cp -r ${viewportAssets}/data/shell $out/share/viewport/shell

            # How xdg-desktop-portal learns this backend exists. Without the
            # file the frontend does not know the name "viewport" refers to
            # anything, so a config naming it matches nothing and the request
            # goes to whichever backend is left.
            mkdir -p $out/share/xdg-desktop-portal/portals
            cp ${viewportAssets}/data/portal-share/xdg-desktop-portal/portals/viewport.portal \
              $out/share/xdg-desktop-portal/portals/viewport.portal
            # The session target the compositor starts, so that the portal
            # frontend's Requisite=graphical-session.target is satisfied. Under
            # NixOS the module declares this itself; the copy here is for a
            # system installing the package on its own.
            mkdir -p $out/lib/systemd/user
            cp ${viewportAssets}/data/systemd/user/viewport-session.target \
              $out/lib/systemd/user/viewport-session.target

            cp ${viewportAssets}/data/fallback.html $out/share/viewport/fallback.html
            cp ${viewportAssets}/data/config.example.json $out/share/viewport/config.example.json
            mkdir -p $out/share/man/man1
            cp ${viewportAssets}/docs/viewport.1 $out/share/man/man1/viewport.1

            # Which engine this package was built to use.
            #
            # The binary picks a default of its own — the in-process engine
            # when it was compiled in, the out-of-process one otherwise — and
            # that default cannot know which shell program was installed beside
            # it. A `chromium` package whose compositor went looking for
            # `viewport-shell-gtk` came up windows-only with the reason in the
            # log, which is exactly the case this closes.
            #
            # `--set` and not `--set-default`, which it was until it bit.
            #
            # A running session exports this to every process it starts, so a
            # terminal inside a `cef` desktop has `VIEWPORT_SHELL_BACKEND=cef`
            # in its environment — and `--set-default` then does nothing for a
            # `nix run .#webkitgtk` typed into that terminal. The webkitgtk
            # package came up on cef, which is the one engine that cannot draw
            # a wallpaper terminal, and the refusal named an engine the user
            # had not asked for.
            #
            # A package named for an engine runs that engine. `--shell-backend`
            # still wins over both, which is where "use something else" lives.
            wrapProgram $out/bin/viewport \
              --set VIEWPORT_SHELL_BACKEND ${shellBackend} \
              --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath (with pkgs; [
                vulkan-loader
                libgbm
                libglvnd
                libxkbcommon
                wayland
                seatd
                libinput
                udev
                pam
              ])}
          '' + pkgs.lib.optionalString (shellBackend == "webkitgtk") ''
            # The shell process, which the compositor starts by looking beside
            # itself in bin/. This is where the GTK hook's environment goes:
            # the schemas, the GIO modules and the MIME database.
            makeWrapper ${viewport-shell-gtk}/bin/viewport-shell-gtk \
              $out/bin/viewport-shell-gtk "''${gappsWrapperArgs[@]}"
          '' + pkgs.lib.optionalString (shellBackend == "cef") ''
            # The shell process, from its own derivation: the crate is outside
            # the workspace, so it cannot be built as a `-p` of this one.
            ln -s ${viewport-shell-cef}/bin/viewport-shell-cef $out/bin/
          '' + pkgs.lib.optionalString (shellBackend == "chromium") ''
            # The engine, named rather than looked for. `chromium` on PATH is
            # whatever the session happens to have installed, and a desktop
            # should not change engine because a user installed a browser.
            # `chromiumBin` names a different one — Google Chrome is the same
            # Blink and the same DevTools protocol — and `--set-default`
            # still lets VIEWPORT_CHROMIUM_BIN win at runtime.
            makeWrapper ${viewport-shell-chromium}/bin/viewport-shell-chromium \
              $out/bin/viewport-shell-chromium \
              --set-default VIEWPORT_CHROMIUM_BIN ${
                if chromiumBin != null
                then pkgs.lib.escapeShellArg chromiumBin
                else "${pkgs.chromium}/bin/chromium"
              }
          '' + pkgs.lib.optionalString (shellBackend == "servoshell") ''
            # The engine, named rather than looked for, for the reason above:
            # a desktop should not change engine because a user installed a
            # browser. nixpkgs' `servo` attribute installs `servoshell`.
            makeWrapper ${viewport-shell-servoshell}/bin/viewport-shell-servoshell \
              $out/bin/viewport-shell-servoshell \
              --set-default VIEWPORT_SERVOSHELL_BIN ${pkgs.servo}/bin/servoshell
          '' + ''
            runHook postInstall
          '';

          meta = with pkgs.lib; {
            description =
              "The Smithay rewrite of the Viewport compositor, shell on ${shellBackend}";
            platforms = platforms.linux;
            mainProgram = "viewport";
          };
        });

        # The engine in-process: what this project has always built.
        wpe = mkViewport { shellBackend = "wpe"; };

        # The engine out of process, from nixpkgs' prebuilt WebKitGTK. Nothing
        # in this closure is built from a WebKit tarball.
        webkitgtk = mkViewport { shellBackend = "webkitgtk"; };

        # Blink, in a browser this does not link. The heaviest closure of the
        # three and the lightest build: nothing here compiles an engine, and
        # the one it runs is nixpkgs' chromium.
        chromium = mkViewport { shellBackend = "chromium"; };

        # The same Blink, embedded rather than driven. No browser process, no
        # DevTools pipe over a socket — the protocol goes straight into the
        # library — and the engine is nixpkgs' prebuilt libcef.
        cef = mkViewport { shellBackend = "cef"; };

        # Servo, without compiling Servo. nixpkgs builds `servoshell` and this
        # drives it: the shell process starts the browser with a user script
        # that carries the bridge, so the closure has an engine in it and the
        # build has none. The other half of the trade —
        # `crates/viewport-shell-servo`, which embeds the engine — is not
        # packaged here, because packaging it would be packaging a Servo build.
        servoshell = mkViewport { shellBackend = "servoshell"; };

        # Shared by the two Rust shells below, which differ only in toolchain.
        rustDeps = with pkgs; [
            pkg-config
            # drm-sys and input-sys generate their bindings with bindgen, which
            # needs libclang and the C headers found for it.
            rustPlatform.bindgenHook

            # scripts/integration.sh compiles the Wayland clients that
            # tests/capture.test.sh and tests/lock.test.sh drive. They need a
            # C compiler and the marshalling code for the protocols they
            # speak, and nothing else — no wlroots, no WebKit, which is what
            # keeps the whole integration suite on an unassisted runner.
            wayland-scanner

            libdrm
            libgbm
            libinput
            seatd
            udev
            wayland
            wayland-protocols
            libxkbcommon
            pipewire

            # The headless backend composites captures through a surfaceless
            # EGL display, so the tests that ask for a pixel need a GL stack —
            # libglvnd for the EGL dispatch and mesa for the software driver
            # behind it. This is what a CI runner with no /dev/dri renders
            # with, and the reason that backend is GLES rather than Vulkan.
            libglvnd
            mesa

            # The CEF shell, crates/viewport-shell-cef. `cef-dll-sys` builds
            # `libcef_dll_wrapper` out of the CEF distribution's own source
            # with cmake and ninja — the engine itself is a prebuilt blob and
            # is not compiled by anything here.
            cmake
            ninja

            # The out-of-process shell, crates/viewport-shell-gtk.
            #
            # Both are prebuilt in cache.nixos.org, which is the entire point
            # of that backend: it costs this shell a download, where the WPE
            # backend costs a four-hour WebKit build no cache has. Same WebKit
            # version underneath — 2.54.3 — different port.
            gtk4
            webkitgtk_6_0

            # Not linked — spawned, as in runtimeDeps. The compositor brings
            # up the real Xwayland binary off PATH, and without it in this
            # shell tests/xwayland-focus.test.sh has no X server to ask.
            xwayland

            # tests/xwayland-warp-hint-client.c hides the cursor the way a
            # game does — XFixesHideCursor is what Xwayland keys its pointer
            # lock off, and a window cursor of None only means "inherit".
            libXfixes

            # tests/xwayland-xtest-client.c emulates input the way every X
            # client has for forty years — XTestFakeRelativeMotionEvent — which
            # is the request tests/xwayland-xtest-portal.test.sh follows from
            # Xwayland to this compositor's RemoteDesktop portal. XTest.h
            # includes XInput.h, so the client needs that header too.
            libXtst
            libXi

            # Likewise for the bus: the compositor claims its portal name at
            # startup, so tests/screencast-restore.test.sh puts the whole run
            # inside a `dbus-run-session` of its own. Without it that test can
            # only skip, and the portal half of the suite goes untested.
            dbus

            # tests/xwayland-xtest-portal.test.sh asks Xwayland's liboeffis to
            # reach `org.freedesktop.portal.Desktop` on that session bus; the
            # frontend is activated by name from the bus's service dirs. A
            # NixOS profile supplies it; a runner has no profile, so without
            # the package the strict CI run sees no portal frontend and fails
            # the suite instead of exercising it.
            xdg-desktop-portal

            # And for tests/clipboard.test.sh, which needs a real client to
            # offer a real selection and another to ask for it: a Wayland
            # selection exists only while the client offering it is running,
            # so nothing in-process can stand in for one.
            wl-clipboard

            # tests/view-ipc.test.sh's view.configured clamp needs a client
            # that advertises a minimum size, and foot is the one the suite
            # uses (6x13). Without it the check skips — and under CI the suite
            # now counts a missing dependency as a failure rather than a
            # green skip, so the package belongs here or the job goes red for
            # a reason nobody reads. See scripts/integration.sh's
            # VIEWPORT_STRICT_TESTS and the test's own note.
            foot

            # tests/shell-stop.test.sh (the shell stub), tests/workspace.test.sh
            # (drives the control socket) and tests/bench-shell-parse.test.sh
            # (the pacing parser is the Python harness itself) all exec
            # python3. None was in this shell — locally the host profile
            # covered it, on a runner it did not — so under strict mode they
            # skipped to a failure. The package belongs here for the same
            # reason foot does.
            python3
        ];

        # The environment both need, extracted for the same reason: an ASan
        # run that rendered through a different EGL driver than the ordinary
        # one would be testing a different program.
        rustEnv = {
          # As in the default shell: viewport-web links libgbm, and smithay's
          # wayland_frontend pulls in xkbcommon, both at build time.
          LIBRARY_PATH = "${pkgs.lib.makeLibraryPath [ pkgs.libgbm pkgs.libxkbcommon ]}";
          # Where libglvnd looks for an EGL driver.
          #
          # This is the whole reason the capture tests can run on a hosted
          # runner. libglvnd is a dispatch library: libEGL.so.1 provides no
          # driver of its own, it loads one named by a JSON file in
          # /usr/share/glvnd/egl_vendor.d or /run/opengl-driver/... — and a
          # GitHub runner has neither, while NixOS has the second, which is
          # why this worked on a workstation and failed in CI.
          #
          # With no vendor loaded there are no EGL client extensions at all,
          # so the failure is not "surfaceless is unsupported" but "nothing
          # supports anything":
          #
          #   Missing extensions: ["EGL_MESA_platform_surfaceless"]
          #   Unable to find suitable EGL platform
          #
          # Naming our own mesa fixes it and makes it reproducible where there
          # is nothing else to name — but only there. See the guard in the
          # shellHook: on a machine that has a driver of its own, naming ours
          # loads two Mesas into one process.
          shellHook = ''
            # ash dlopens libvulkan.so.1 and winit dlopens libwayland-client;
            # the tests that ask for a device skip themselves without one, but
            # they have to get as far as the dlopen to do it. The renderer's
            # own tests live in its repository now, but this compositor still
            # opens a Vulkan device in its own.
            #
            # libglvnd is libEGL.so.1, which Smithay dlopens through a
            # LazyLock that panics rather than returning an error. The headless
            # backend catches that so a machine without it still runs
            # everything that does not want pixels — but a shell meant for
            # running the tests should have it, or the capture tests quietly
            # test nothing.
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath [
              pkgs.vulkan-loader
              pkgs.wayland
              pkgs.libxkbcommon
              pkgs.libgbm
              pkgs.libglvnd
              pkgs.mesa
              # The built-in lock screen dlopens libpam.so.0.
              pkgs.pam
            ]}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

            # The EGL driver, and only when the host has none of its own.
            #
            # Setting this unconditionally puts two Mesas in one process on any
            # machine that already has a driver. The vendor JSON names an
            # `libEGL_mesa.so` from the mesa this flake pins, its state tracker
            # then loads the *host's* gallium for the card that is actually
            # there, and the two are different builds:
            #
            #   #3 si_finalize_nir ()          from .../libgallium-26.3.0-devel.so
            #   #4 st_prog_to_nir_postprocess () from .../libgallium-26.2.0.so
            #
            # which segfaults in nir_opt_dce the first time anything compiles a
            # shader — `cargo test -p viewport-web` dies on `read_pixels`, and
            # it dies inside the pre-commit hook rather than when the same
            # binary is run by hand, because the hook is what has this shell's
            # environment. A host driver is coherent with itself, so where
            # there is one it is the one to use; a hosted runner has neither
            # directory and gets ours, which is what this was for.
            if [ ! -d /run/opengl-driver/share/glvnd/egl_vendor.d ] \
               && [ ! -d /usr/share/glvnd/egl_vendor.d ]; then
              export __EGL_VENDOR_LIBRARY_DIRS=${pkgs.mesa}/share/glvnd/egl_vendor.d
            fi
          '';
        };

        # The workstation shell, in two versions: with the engine and without.
        #
        # `nix develop` takes the one without, because entering the shell is the
        # first thing anyone does with this repository and it used to mean a
        # four-hour WebKit build nobody asked for. `nix develop .#wpe` is the
        # one that has it, and is what working on crates/viewport-web needs.
        workstationShell = { engine }: pkgs.mkShell {
          packages = nativeDeps
            ++ (if engine then runtimeDeps else runtimeDepsWithoutEngine)
            ++ prebuiltEngines
            ++ (with pkgs; [
            gdb
            valgrind
            clang-tools
            wayland-utils
            weston # weston-terminal / weston-simple-egl as test clients
            foot
            # start.sh runs the compositor under `nix develop`, so this PATH is
            # inherited by every client it spawns, terminals included. The
            # stdenv bash is built --disable-readline --disable-progcomp, which
            # makes ~/.bashrc error out and leaks starship's PS1 escapes.
            bashInteractive

            # The Rust rewrite. nixpkgs ships a `cargo` on this system without a
            # matching `rustc`, which fails at the first build rather than at
            # setup, so both are named explicitly here.
            rustc
            cargo
            rustfmt
            clippy
            rust-analyzer

            # ------------------------------------------------------------
            # Servo.
            #
            # Taken from nixpkgs' own servo derivation
            # (pkgs/by-name/se/servo/package.nix) rather than worked out by
            # trial and error. Servo is a Cargo source dependency, not an
            # installable package: it is an rlib, and Rust has no stable ABI,
            # so it has to be compiled inside our build. The nixpkgs
            # derivation is therefore useful for its recipe and not its
            # output.
            # ------------------------------------------------------------
            cmake
            llvm
            llvmPackages.libstdcxxClang
            m4
            perl
            yasm
            python311
            rustPlatform.bindgenHook

            fontconfig
            freetype
            harfbuzz
            libunwind
            libGL
            zlib
            udev
            gst_all_1.gstreamer
            gst_all_1.gst-plugins-base
            gst_all_1.gst-plugins-good
            gst_all_1.gst-plugins-bad

            # The shell's buffer is allocated with GBM and imported through
            # EGL. nixpkgs splits libgbm out of mesa, and the EGL dispatch
            # library lives in libglvnd — the vendor driver under
            # /run/opengl-driver only provides libEGL_mesa.
            libgbm
            libglvnd
          ]);

          # viewport-web links against libgbm, and smithay's wayland_frontend
          # pulls in xkbcommon, both at build time.
          LIBRARY_PATH = "${pkgs.lib.makeLibraryPath [ pkgs.libgbm pkgs.libxkbcommon ]}";

          # The same distribution `packages.cef` builds against, in the flat
          # layout `cef-dll-sys` expects. Without it that crate downloads a CEF
          # of its own, so building the default backend by hand and building it
          # through Nix would not be building the same thing.
          CEF_PATH = cefDistribution;

          shellHook = ''
            # Everything the Rust build dlopens rather than links.
            #
            # winit is built with `wayland-dlopen`, so it looks for
            # libwayland-client.so.0 at runtime and reports nothing more useful
            # than "Failed to initialize an event loop" when it cannot find it.
            # khronos-egl dlopens libEGL.so.1, which lives in libglvnd —
            # /run/opengl-driver only provides the mesa vendor driver.
            #
            # Appended, not assigned: replacing this variable is what broke the
            # winit backend the first time.
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath [
              pkgs.wayland
              pkgs.libxkbcommon
              pkgs.libglvnd
              pkgs.libgbm
              # ash dlopens libvulkan.so.1.
              pkgs.vulkan-loader
              # Servo dlopens these at runtime.
              pkgs.fontconfig
              pkgs.freetype
              pkgs.harfbuzz
              pkgs.libunwind
              pkgs.libGL
              pkgs.zlib
              pkgs.udev
              pkgs.libx11
              pkgs.libxcursor
              pkgs.libxi
              pkgs.libxrandr
              # The built-in lock screen dlopens libpam.so.0.
              pkgs.pam
            ]}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

            echo "viewport devshell"
            # MISSING here is the ordinary state, not a broken shell: the engine
            # is only in `nix develop .#wpe`. Said this way so that a wpe build
            # failing to find it points at which shell to be in.
            echo "  wpe-webkit  : $(pkg-config --modversion wpe-webkit-2.0 2>/dev/null || echo 'MISSING (nix develop .#wpe)')"
            echo "  wpe-platform: $(pkg-config --modversion wpe-platform-2.0 2>/dev/null || echo 'MISSING (nix develop .#wpe)')"
            echo "  rustc       : $(rustc --version 2>/dev/null || echo MISSING)"
            echo
            echo "  cargo test --workspace                # the Rust rewrite"
            echo "  VIEWPORT_REQUIRE_GPU=1 cargo test -p viewport-web   # dma-buf, for real"

            # The gate on a commit is `.githooks/pre-commit`; the gate on a
            # push is the workflow in .github/workflows/ci.yml. `nix flake
            # check` is neither — this flake has no `checks` attribute, so it
            # would only build the packages. The hook is off until git is told
            # where the hooks live, and nothing else can say so: a hook that
            # is not installed does not run, so it cannot complain about not
            # running, and the first sign is a commit that would not have
            # passed. This shell is the one place every contributor already
            # goes through.
            if [ -d .git ] && [ "$(git config --get core.hooksPath || true)" != ".githooks" ]; then
              echo
              echo "  ! the pre-commit checks are not installed. To enable them:"
              echo "        git config core.hooksPath .githooks"
            fi
          '';
        };

      in
      {
        packages = {
          # Named for the engine that draws the shell, because that is the only
          # thing that differs between them: `.#wpe`, `.#webkitgtk`, `.#cef`,
          # `.#chromium`, `.#servoshell`. `wpewebkit` is the engine itself
          # rather than a compositor, which is why it does not follow the
          # pattern — and `servo`, the embedded one, is absent because it is
          # built by hand rather than packaged. See `mkViewport` above.
          inherit wpe webkitgtk chromium cef servoshell wpewebkit;
          inherit viewport-bin viewport-shell-cef viewport-shell-chromium viewport-shell-gtk viewport-shell-servoshell;

          # The old name, from before these were named for the engine. It
          # follows the default rather than staying pinned to the backend that
          # happened to be the only one when it was the only name — a system
          # that asked for "the Viewport from this flake" should get the one
          # this flake recommends.
          #
          # Which means a pin to this name changes backend when the default
          # does. That is the intent and it is worth knowing: name `.#wpe`,
          # `.#webkitgtk`, `.#chromium`, `.#cef` or `.#servoshell` to be held
          # to one.
          viewport-smithay = chromium;
          # `viewport` used to be here too, the wlroots build, and was the
          # default. Both compositors produced a binary called `viewport`, so a
          # system installed one or the other; there is only one now.
          #
          # The default is `chromium`: the engine is nixpkgs' `chromium`
          # itself, started as a child process and not linked, so it tracks
          # every security update nixpkgs ships. `cef` embeds the same Blink
          # as a prebuilt blob that only moves when `cef-binary` does, and the
          # crate has to track that line by hand — a crate a line ahead of the
          # engine has its API version refused at run time and the shell dies
          # on every call. Freshness is worth the margin: chromium paints at
          # 0.261% of a core per frame against cef's 0.230 and webkitgtk's
          # 0.240, at the same rate, and carries about 45 MB more PSS than
          # cef. See docs/benchmarks.md, "servoshell, measured against the
          # other three", where those three were measured together; this
          # comment does not repeat the table.
          #
          # `cef` stays the cheapest per painted frame and a name to ask for,
          # its crate pinned to `cef-binary`'s line. It costs about 145 MB
          # more resident than `webkitgtk`, which is the argument for that one
          # on a machine short of memory rather than CPU.
          #
          # `servoshell` is the lightest desktop of the five and paints a
          # third as often under load — 14 frames a second against 43 — so it
          # is a name to ask for rather than the landing place. `wpe` beats
          # everything on every column and is the one that compiles WebKit:
          # several hours before a machine that has just switched to this
          # configuration has a desktop at all.
          default = chromium;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # A disposable machine to try it in: `nix run .#vm` opens a QEMU
          # window with the whole desktop inside, on a virtual GPU it really
          # does take DRM master on. The alternative to this was a nested run,
          # which does not exercise the DRM path at all, or a TTY, which takes
          # the screen. See nix/vm.nix.
          vm = self.nixosConfigurations.vm.config.system.build.vm;

          # The same desktop as a disk somebody else can boot: `nix build .#vdi`
          # leaves ./result/viewport.vdi, which VirtualBox attaches as-is.
          #
          # The conversion is the last step of the image build rather than
          # something done to the file afterwards, because `make-disk-image`
          # knows raw, qcow2 and vpc and VDI is not one of them. VirtualBox's
          # own converter does it, which is what nixpkgs' virtualbox-image.nix
          # does; the difference is that it goes on to wrap the result in an
          # OVA and this stops at the disk. See nix/vdi.nix.
          vdi = import "${nixpkgs}/nixos/lib/make-disk-image.nix" {
            inherit pkgs;
            inherit (pkgs) lib;
            config = self.nixosConfigurations.vdi.config;
            name = "viewport-vdi";
            # The store holds a 1.3 GB engine before anything else is counted,
            # and the machine builds a second copy of the compositor from
            # GitHub on first login. The VDI is dynamic and grows into this
            # rather than starting at it.
            diskSize = 24576;
            format = "raw";
            # VirtualBox boots BIOS by default, so an MBR disk with GRUB in it.
            partitionTableType = "legacy";
            label = "nixos";
            postVM = ''
              export HOME=$PWD
              export PATH=${pkgs.virtualbox}/bin:$PATH
              echo "converting to VDI..."
              VBoxManage convertfromraw "$diskImage" viewport.vdi --format VDI
              rm -f "$diskImage"
              mv viewport.vdi $out/viewport.vdi
            '';
          };
        };

        # --------------------------------------------------------------------
        # The Rust rewrite, and nothing else.
        #
        # `devShells.default` carries every prebuilt engine and the tools to
        # drive a session, which is right for a workstation and more than CI
        # needs. `.#wpe` carries the WebKit build on top of it — four hours
        # that no binary cache has, which is why no job in
        # .github/workflows/ci.yml enters that shell.
        #
        # `cargo test --workspace` needs none of it. The web engine is behind
        # the `wpe` feature, off by default, and crates/viewport-web/build.rs
        # only probes pkg-config when it is on — so the default build is
        # Smithay, DRM, libinput and libseat, all of which substitute in
        # seconds. That is what makes a Rust job affordable on an unassisted
        # hosted runner, which in turn is what gets these 34k lines tested on
        # every push.
        # --------------------------------------------------------------------
        devShells.rust = pkgs.mkShell (rustEnv // {
          packages = (with pkgs; [ rustc cargo rustfmt clippy cargo-deny cargo-mutants ]) ++ rustDeps;
        });

        # --------------------------------------------------------------------
        # The same suite under AddressSanitizer.
        #
        # What this is for is narrower than it looks. Rust already rules out
        # the use-after-free that ASan over the C compositor kept finding —
        # outputs and views outliving what points at them, see
        # docs/RUST-REWRITE.md. What it does not rule out is the ~187 `unsafe`
        # blocks and the FFI: WebKit, EGL, libinput, Vulkan. That boundary is
        # where the memory bugs still live, and instrumenting the Rust side
        # covers *both* halves of it, which the C job never did.
        #
        # The mistake that outlives Rust's guarantees — a stale view id, a
        # WeakOutput that stops upgrading — is a logic bug and no sanitizer
        # finds it. That is what the hotplug churn in
        # crates/viewport/tests/control_socket.rs is for. The churn is the
        # test; this is the amplifier.
        #
        # Nightly because -Zsanitizer is unstable, and only here: `nightly` is
        # never applied as an overlay, so nothing else in this flake changes
        # toolchain and the WPE WebKit path stays put.
        #
        # rust-src, because -Zbuild-std recompiles the standard library with
        # the same instrumentation. Without it std is uninstrumented and an
        # overflow inside a Vec operation reads as a clean run.
        # --------------------------------------------------------------------
        devShells.asan = pkgs.mkShell (rustEnv // {
          packages = [
            (nightly.default.override {
              extensions = [ "rust-src" ];
            })
          ] ++ rustDeps;

          # Leak checking off, as in the C sanitizer job and for the same
          # reason: the Wayland and GL libraries hold one-time allocations at
          # exit, so every run would be red for something that is not this
          # project's. Use-after-free and out-of-bounds are unaffected, and
          # they are what is being hunted.
          ASAN_OPTIONS = "detect_leaks=0:detect_odr_violation=0:abort_on_error=1";
        });


        devShells.default = workstationShell { engine = false; };
        # The engine, for crates/viewport-web and the `wpe` feature. Named so
        # that the build is asked for rather than walked into.
        devShells.wpe = workstationShell { engine = true; };
      }) // {

      # ----------------------------------------------------------------------
      # The machine `nix run .#vm` boots. Declared here rather than inside
      # `eachDefaultSystem` because a NixOS configuration names its own system
      # and there is only one of these.
      nixosConfigurations.vm = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.default
          ./nix/vm.nix
        ];
      };

      # The machine on the disk `nix build .#vdi` writes. Same desktop, and
      # nothing else in common with the one above: this one has a bootloader
      # and its own root filesystem, because it is booted by a hypervisor
      # somebody else is running. See nix/vdi.nix.
      nixosConfigurations.vdi = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.default
          ./nix/vdi.nix
        ];
      };

      # ----------------------------------------------------------------------
      # Portal wiring, on its own so it can be imported without adopting the
      # session module. Getting screen sharing working is four lines of routing
      # that nobody should have to rediscover: a browser's getDisplayMedia
      # simply rejects, and no log anywhere names a portal or a desktop.
      nixosModules.portal = { config, lib, pkgs, ... }:
        let
          cfg = config.programs.viewport;
        in
        {
          options.programs.viewport.package = lib.mkOption {
            type = lib.types.package;
            default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            defaultText = lib.literalExpression "viewport-smithay.packages.\${system}.default";
            description = ''
              The Viewport package this system runs.

              Declared here rather than in the session module because the
              portal needs it too: the portal backend *is* the compositor's
              package, and a system that imports only this module — screen
              sharing without adopting the session — would otherwise pull in
              whichever package is the flake's default, on top of whichever one
              it actually installed. Two compositors in the closure, one of
              them a 1.3 GB Chromium, for a configuration that asked for
              neither.
            '';
          };

          options.programs.viewport.portals.enable =
            lib.mkEnableOption "xdg-desktop-portal wiring for Viewport" // {
              description = ''
                Route the portal interfaces Viewport does not implement to
                backends that do. Without this, screen sharing does not work:
                the frontend exposes no ScreenCast interface at all and
                applications report only that the request was not allowed.
              '';
            };

          config = lib.mkIf config.programs.viewport.portals.enable {
            xdg.portal = {
              enable = true;

              # Screenshot, and ScreenCast's fallback chain include the wlr
              # backend for other compositors on the same seat.
              # Viewport speaks the wlr-screencopy and ext-image-copy-capture
              # protocols this backend needs.
              wlr.enable = lib.mkDefault true;
              # The compositor answers Settings and ScreenCast itself, and the
              # frontend only learns that from the .portal file this package
              # installs — a config naming "viewport" with no declaration
              # behind it matches nothing, and the request quietly goes
              # somewhere else.
              #
              # Whichever compositor package the session is installed with, so
              # that a system on the default backend does not acquire a WebKit
              # build by turning portals on. `or` because this module can be
              # imported without the session one, in which case there is no
              # `package` option to read — the same reason `cfg.enable or false`
              # is written that way above.
              extraPortals = [
                pkgs.xdg-desktop-portal-gtk
                (cfg.package or self.packages.${pkgs.stdenv.hostPlatform.system}.default)
              ];

              # Named for XDG_CURRENT_DESKTOP's first entry, which the
              # compositor sets to "viewport:wlroots".
              #
              # Settings has to name viewport — that interface is answered by
              # the compositor itself, and without it every application falls
              # back to a light theme. Everything else goes to GTK or to
              # whatever else is installed; naming viewport as the default
              # would make it preferred for interfaces it does not implement,
              # which is not an error anyone sees, only an interface that
              # never appears on the bus.
              config.viewport = {
                default = [ "gtk" "*" ];
                "org.freedesktop.impl.portal.Settings" = [ "viewport" "gtk" ];
                # ScreenCast is answered by the compositor itself, because
                # the wlroots portal can only offer monitors: wlr-screencopy
                # captures outputs and nothing else, so an application asking
                # to share a window is handed a whole screen. Viewport
                # composites windows already, and owning the interface is what
                # lets it offer one. `wlr` stays in the chain after
                # `viewport` for any other compositor/session shape that does
                # not answer ScreenCast itself.
                "org.freedesktop.impl.portal.ScreenCast" = [ "viewport" "wlr" ];
                # RemoteDesktop has to name whoever ScreenCast named. It is
                # that interface plus input injection, served from the same
                # object out of the same session table, and the frontend uses
                # one session handle across the two — so a configuration
                # sending ScreenCast here and RemoteDesktop elsewhere is the
                # one that cannot work.
                "org.freedesktop.impl.portal.RemoteDesktop" = [ "viewport" "wlr" ];
                # Screenshot is answered here too: a screenshot of a window,
                # rather than of the screen the window is on, needs the
                # compositor that composited it.
                "org.freedesktop.impl.portal.Screenshot" = [ "viewport" "wlr" ];
                # Inhibit is answered by the compositor for the plainest
                # reason of all: what is being inhibited is its own idle
                # timer, which is where the lock and blank deadlines live.
                # Nothing else in the session can hold off a deadline it
                # cannot see.
                "org.freedesktop.impl.portal.Inhibit" = [ "viewport" "gtk" ];
                # GlobalShortcuts likewise: a chord has to be resolved before
                # the focused window sees the key, and the compositor is the
                # only thing in the session that sees one first.
                "org.freedesktop.impl.portal.GlobalShortcuts" = [ "viewport" "gnome" ];
              };
            };
          };
        };

      # ----------------------------------------------------------------------
      # NixOS module: session entry + seatd, so viewport can be picked from a
      # display manager or launched straight from a TTY.
      # ----------------------------------------------------------------------
      nixosModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.programs.viewport;
          inherit (lib) mkDefault mkEnableOption mkOption mkIf types literalExpression;

          # The compositor reads plain JSON, so the module's job is only to
          # render these options into a file and point --config at it.
          #
          # A key that is emitted unconditionally is a key that overrides the
          # compositor's own default, so an option whose default is worse than
          # the compositor's must be omitted rather than written. url is the
          # case that bit: writing http://localhost:3000 for a user who set
          # nothing pointed the shell at a port with nothing behind it, and the
          # session came up on fallback.html after the first-paint timeout.
          # timeout_ms is safe to write because 5000 is what src/main.c already
          # uses.
          configFile = pkgs.writeText "viewport-config.json" (builtins.toJSON
            ({
              timeout_ms = cfg.timeoutMs;
              # Written even though the binary would pick the same thing on its
              # own: the two builds differ only in what is in bin/, so a config
              # that says which engine it expects is the difference between a
              # blank desktop and a log line naming the reason for it.
              shell_backend = cfg.shellBackend;
            }
            // lib.optionalAttrs (cfg.url != null) { inherit (cfg) url; }
            // lib.optionalAttrs cfg.urlSpan { url_span = true; }
            // lib.optionalAttrs (cfg.terminal != null) { inherit (cfg) terminal; }
            // lib.optionalAttrs (cfg.menu != null) { inherit (cfg) menu; }
            // lib.optionalAttrs (cfg.binds != { }) { inherit (cfg) binds; }
            // lib.optionalAttrs (cfg.bindsOverride != { })
              { binds_override = cfg.bindsOverride; }
            // lib.optionalAttrs (cfg.startup != null) { inherit (cfg) startup; }
            // lib.optionalAttrs (!cfg.vtSwitching) { vt_switching = false; }
            // cfg.settings));
        in
        {
          imports = [ self.nixosModules.portal ];

          options.programs.viewport = {
            enable = mkEnableOption "the Viewport compositor";

            # Internal plumbing, there so a launcher outside a display
            # manager names the same generated file the wayland-session
            # entry below does instead of launching bare and dropping
            # every option rendered into it — `terminal` above all, which
            # the login-shell hooks in nix/vm.nix and nix/vdi.nix set and
            # then never handed over. Exposed through the config rather
            # than rebuilt in those modules, so the two cannot drift: a
            # rebuild there would have to copy this module's rendering key
            # for key and would go silently wrong the first time a key was
            # added here. The hooks pass it only when `userConfig` is off,
            # exactly as the session entry does.
            configFile = mkOption {
              type = types.path;
              internal = true;
              default = configFile;
              description = ''
                Path to the generated bootstrap config rendered from the
                options above. Internal: set the options, not this file.
                A launcher that starts the compositor outside a display
                manager names it with `--config`, unless `userConfig` is
                set — then the user's own
                `~/.config/viewport/config.json` is read and this file is
                unused.
              '';
            };

            shellBackend = mkOption {
              # `servo` is absent on purpose, and it is the one name whose
              # absence is a decision rather than a gap: the embedded Servo
              # shell is not packaged, because packaging it would build the
              # engine inside this flake. A system that wants it sets
              # `programs.viewport.package` to a build of its own, which is
              # also what says where `viewport-shell-servo` came from.
              type = types.enum [ "cef" "webkitgtk" "chromium" "wpe" "servoshell" ];
              # The engine is nixpkgs' `chromium` itself, driven as a child
              # process rather than linked, so it tracks every security update
              # nixpkgs ships — where `cef` embeds a prebuilt blob that only
              # moves when `cef-binary` does, and the crate has to track that
              # line by hand. It installs from a cache and paints at 0.261% of
              # a core per frame against cef's 0.230 and webkitgtk's 0.240, at
              # the same rate. See docs/benchmarks.md.
              #
              # `cef` stays the cheapest per painted frame and costs about
              # 145 MB more resident than `webkitgtk`, which is the argument
              # for that one on a machine short of memory rather than CPU.
              #
              # `servoshell` is the lightest desktop measured and the slowest
              # to paint: 8.5% of a core under load against 9.9 to 11.5, 357 MB
              # against 449 to 639, four processes against nine to twelve, and
              # 14 frames a second against 43 to 48. It is a name to ask for,
              # not the default, and a desk that wants the picture to keep up
              # wants this one.
              #
              # `wpe` beats all of them on CPU and on memory and cannot be
              # installed from a cache nobody has: switching to a configuration
              # that enables Viewport meant several hours of WebKit before the
              # machine had a desktop, and a default that cannot be reached on
              # an ordinary connection is not a default.
              default = "chromium";
              description = ''
                Which engine draws the desktop.

                `cef` embeds Chromium through the Chromium Embedded Framework:
                the engine is a prebuilt library and nothing here compiles one.
                Cheapest per painted frame of the three that build no engine,
                and about 145 MB heavier than `webkitgtk` for it. The blob
                moves only with nixpkgs' `cef-binary`, whose line the crate is
                pinned to.

                `servoshell` is Servo, in the browser nixpkgs' `servo` package
                installs, started as a child process the way `chromium` is. It
                links no engine and compiles none, and the bridge to the page
                is a user script rather than a debugging protocol. The lightest
                desktop of the five in CPU, in memory and in process count, and
                also the slowest to paint by some way — 14 frames a second
                under load against 43 to 48 — so a desktop that should feel
                quick wants the default, `chromium`, instead.

                `webkitgtk` runs the shell page in a separate process, as an
                ordinary Wayland client, on nixpkgs' prebuilt WebKitGTK. The
                lightest of the three, and the answer on a machine short of
                memory rather than CPU. The shell can crash and be restarted
                without the session going with it in either case.

                `wpe` embeds WPE WebKit in the compositor. It is the original
                backend, and it costs a WebKit build of several hours that no
                binary cache has, because `wpewebkit` is not packaged in
                nixpkgs.

                `chromium` is Blink, in a browser started as a child process
                and driven over the DevTools protocol. It links no engine at
                all, so it is the fastest of the three to build and the only
                one whose engine can change without a recompile. The engine is
                nixpkgs' `chromium` itself, so it tracks every security update
                nixpkgs ships. It is the default.

                One further name — `servo`, the same engine embedded rather
                than driven — is recognised by the compositor and has no
                package: it is a cargo dependency on Servo's source, so
                building it builds the engine. See docs/shell-backends.md for
                how, and set `programs.viewport.package` to the result.
              '';
            };

            chromiumBinary = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = literalExpression ''"''${pkgs.google-chrome}/bin/google-chrome-stable"'';
              description = ''
                The browser the `chromium` backend drives, as the path to its
                executable. `null` — the default — keeps nixpkgs' `chromium`,
                the engine the package is built to name.

                Any Chromium-family browser answers: the backend starts one
                and speaks the DevTools protocol to it, and Google Chrome is
                the same Blink with the same protocol. The path is set as
                `VIEWPORT_CHROMIUM_BIN` on the shell process, which the
                environment still overrides at runtime.

                Only the `chromium` backend reads this. The other engines are
                linked or named by their own packages and ignore it.
              '';
            };

            userConfig = mkOption {
              type = types.bool;
              default = false;
              description = ''
                Leave the bootstrap config to the user: the session starts
                without `--config`, so the compositor reads
                `~/.config/viewport/config.json` (or
                `$XDG_CONFIG_HOME/viewport/config.json`) exactly as a launch
                from a TTY does.

                This is the mode for a config written elsewhere — a
                home-manager `xdg.configFile`, say — that the module must not
                replace: `--config` names the one bootstrap file the
                compositor reads, so a generated one shadows the user's
                rather than merging with it.

                The options that render into the generated config — `url`,
                `urlSpan`, `terminal`, `menu`, `binds`, `bindsOverride`,
                `startup`, `vtSwitching`, `timeoutMs` and `settings` — are
                not written in this mode. `shellBackend` still picks the
                package, whose wrapper names the engine either way.
              '';
            };

            url = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = "http://localhost:3000";
              description = ''
                Web endpoint the shell UI is loaded from. `null` writes no
                url key at all, which leaves the compositor on its bundled
                shell — the only endpoint guaranteed to answer on a machine
                that has just been switched to this configuration.
              '';
            };

            urlSpan = mkOption {
              type = types.bool;
              default = false;
              description = ''
                Whether `url` spans every monitor rather than taking the first
                one and leaving the rest to the bundled desktop.

                False is what naming a web page usually means: that site on the
                main screen, a working desktop on the others. True is for a
                shell under development, which is one page across the whole desk
                by definition. See docs/configuration.md.
              '';
            };

            timeoutMs = mkOption {
              type = types.int;
              default = 5000;
              description = ''
                Milliseconds to wait for the shell's first painted frame
                before falling back to the bundled offline page.
              '';
            };

            terminal = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = literalExpression ''"''${pkgs.ghostty}/bin/ghostty"'';
              description = "Command bound to Mod4+Return.";
            };

            menu = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = literalExpression ''"''${pkgs.wmenu}/bin/wmenu-run -i"'';
              description = "Command bound to Mod4+d.";
            };

            bindsOverride = mkOption {
              type = types.attrsOf (types.nullOr types.str);
              default = { };
              example = literalExpression ''
                {
                  "Mod4+Return" = "exec ghostty";
                  "Mod4+d" = null;
                }
              '';
              description = ''
                Keybindings that change the built-in keymap rather than
                replacing it. Every chord not named here keeps its default.

                A null unbinds a chord, letting it reach the focused
                application — which is not the same as leaving it out, since
                leaving it out is what asks for the built-in.

                This is the option you usually want. Use `binds` only to throw
                the whole keymap away and start again.
              '';
            };

            startup = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = literalExpression ''"''${pkgs.firefox}/bin/firefox --kiosk https://example.com"'';
              description = ''
                Command run once, after the compositor is up. Nothing restarts
                it if it exits — point this at a supervised unit if it matters.

                This is how a kiosk names the application it exists to run; see
                examples/kiosk in the source tree.
              '';
            };

            vtSwitching = mkOption {
              type = types.bool;
              default = true;
              description = ''
                Whether Ctrl+Alt+F1..F12 may still switch virtual terminals.

                Leave this alone unless you are building a kiosk. It is checked
                before the config file, before the keymap and before the shell,
                so it is the one thing that still works when a shell never
                paints or the compositor wedges. With it off, a wedged
                compositor cannot be escaped from the keyboard at all — make
                sure you can reach the machine another way first, and disable
                the getty units on the other VTs as well, since this stops the
                compositor handing over the keys rather than removing the
                consoles they would have reached.
              '';
            };

            binds = mkOption {
              type = types.attrsOf types.str;
              default = { };
              example = literalExpression ''
                {
                  "Mod4+Return" = "exec ghostty";
                  "Mod4+Shift+q" = "close";
                  "Mod4+Shift+e" = "exit";
                }
              '';
              description = ''
                The entire keymap, as chord to action. Actions are
                `exec COMMAND`, `close`, `exit`, `reload` or `none`.

                Setting this to a non-empty value replaces the built-in
                defaults entirely, so include an exit binding — otherwise a
                shell that fails to load leaves no way out but a TTY. To change
                a few chords and keep the rest, use `bindsOverride`.
              '';
            };

            settings = mkOption {
              type = types.attrs;
              default = { };
              description = ''
                Extra keys merged into the generated config.json verbatim,
                for options this module does not model yet.
              '';
            };
          };

          # Which package the backend option asks for, unless something has
          # already said. `mkDefault` rather than a declaration: the option
          # itself lives in the portal module, so that a system taking only the
          # portal can set it — see there.
          config = mkIf cfg.enable {
            programs.viewport.package =
              mkDefault (self.packages.${pkgs.stdenv.hostPlatform.system}.${cfg.shellBackend}.override {
                chromiumBin = cfg.chromiumBinary;
              });

            # The session, and the gdb the stall capture insists on.
            #
            # scripts/stall-watch.py runs exactly /run/current-system/sw/bin/gdb
            # and refuses anything else — the lookup it replaced took the first
            # executable of /home/*/.nix-profile/bin/gdb, which is a directory
            # its owner can replace, and that lookup used to end in a root
            # process exec'ing it. Naming a fixed path is only a fix if the
            # path exists, and on a host that has never had a debugger
            # installed it does not: the capture then refuses with "no gdb at
            # ..." instead of taking a backtrace. So the module that installs
            # the unit installs the gdb it runs.
            #
            # gdb's closure is a few hundred MB and is the largest single thing
            # this module adds. That is the price of not executing a binary out
            # of somebody's home; a host that would rather name its own gdb can
            # replace the list (`lib.mkForce [ cfg.package myGdb ]`) and the
            # capture will still ask for the fixed path.
            environment.systemPackages = [ cfg.package pkgs.gdb ];

            # The config-rendering options are a no-op in userConfig mode;
            # say so rather than let a setting silently not reach the session.
            # The full list the `userConfig` option documents -- including
            # `urlSpan`, `vtSwitching` and `timeoutMs`, whose non-default
            # values (`true`, `false` and != 5000) are the only ones that
            # would have been written into the generated config at all.
            warnings = lib.optional
              (cfg.userConfig && (cfg.url != null || cfg.urlSpan
                || cfg.terminal != null || cfg.menu != null
                || cfg.binds != { } || cfg.bindsOverride != { }
                || cfg.startup != null || !cfg.vtSwitching
                || cfg.timeoutMs != 5000 || cfg.settings != { }))
              "programs.viewport: userConfig leaves the bootstrap config to the user's ~/.config/viewport/config.json, so url, urlSpan, terminal, menu, binds, bindsOverride, startup, vtSwitching, timeoutMs and settings are not written.";

            # What makes the user manager's session graphical, which on a
            # compositor started from a TTY nothing else does.
            #
            # graphical-session.target refuses a manual start, so the
            # compositor starts this instead and the binding brings the other
            # one with it. xdg-desktop-portal carries
            # Requisite=graphical-session.target as of 1.22 and fails its job
            # outright while that is inactive — no frontend, no Settings
            # interface, and every application on a light theme with nothing in
            # the log to say why.
            systemd.user.targets.viewport-session = {
              description = "Viewport compositor session";
              bindsTo = [ "graphical-session.target" ];
              wants = [ "graphical-session-pre.target" ];
              after = [ "graphical-session-pre.target" ];
            };

            services.seatd.enable = true;
            security.polkit.enable = true;
            hardware.graphics.enable = true;

            # The stall capture, and the only place its privilege lives.
            #
            # scripts/stall-watch.py attaches gdb to the compositor and takes
            # every thread's backtrace when the event loop stops answering.
            # That needs CAP_SYS_PTRACE while kernel.yama.ptrace_scope is
            # non-zero, which is the default — but it does not need root, and
            # giving it root was the defect: the script then resolved gdb out
            # of /home/*/.nix-profile (a directory its owner can replace),
            # accepted a control socket from world-writable /tmp, and wrote the
            # result into that socket owner's home through a symlink-following
            # open().
            #
            # The capability goes here instead of into a sysctl. The unit runs
            # as the socket's owner (`User=%i`), carries that one capability as
            # an ambient set, and can write nothing outside its own
            # StateDirectory= — which is where the capture file goes, so the
            # backtrace lands in a directory that user owns and nobody else
            # can read. kernel.yama.ptrace_scope is deliberately untouched:
            # zero would weaken ptrace protection for every process on the
            # host, a much larger grant than one backtrace needs.
            #
            # Nothing starts this on its own. It is a diagnostic someone asks
            # for, so the template is installed and never enabled; the script
            # starts one instance per user (`viewport-stall-capture@codebam`)
            # and tails what it writes.
            systemd.services."viewport-stall-capture@" = {
              description = "Capture backtraces from a stalled Viewport event loop (%i)";
              serviceConfig = {
                Type = "simple";
                User = "%i";
                ExecStart = "${pkgs.python3}/bin/python3 ${./scripts/stall-watch.py} --inside-unit";
                AmbientCapabilities = [ "CAP_SYS_PTRACE" ];
                # Everything but the one capability the attach needs is
                # dropped, so this process can ptrace and do almost nothing
                # else: no setuid or setgid files, no writing outside its own
                # state directory, no new privileges for gdb.
                CapabilityBoundingSet = [ "CAP_SYS_PTRACE" ];
                NoNewPrivileges = true;
                ProtectSystem = "strict";
                ProtectHome = "read-only";
                PrivateTmp = true;
                RestrictSUIDSGID = true;
                StateDirectory = "viewport-stall-capture/%i";
                StateDirectoryMode = "0700";
                # The script names gdb by absolute path; PATH is still set
                # because gdb looks up its own helpers and debuginfod by name.
                Environment = [ "PATH=/run/current-system/sw/bin" ];
              };
            };

            # The built-in lock screen's PAM policy. The authenticator
            # (crates/viewport/src/lock.rs) prefers a service named after the
            # compositor and falls back to `login` where there is none; this
            # is the policy it prefers — the same default pam_unix stack
            # swaylock and gtklock get. The library itself reaches the
            # compositor through the package's wrapper, not through here.
            security.pam.services.viewport = { };

            # The accessibility bus.
            #
            # The desktop is a web page, so the engine has already built a real
            # accessibility tree out of it — and GTK4 and WebKitGTK both speak
            # AT-SPI themselves rather than through a bridge library, so with
            # the `webkitgtk` backend the whole of that tree is one bus away
            # from Orca. The bus is the part a session has to supply, and a
            # compositor started from a TTY has no desktop environment behind
            # it to have supplied one: without this, `org.a11y.Bus` is not even
            # activatable, every backend's tree goes nowhere, and nothing
            # anywhere says why.
            #
            # `mkDefault` and not a hard set, so a system that wants it off can
            # say so. It costs nothing to leave on: `at-spi-bus-launcher` is
            # D-Bus activated, so nothing starts until a screen reader asks for
            # it. See docs/shell-backends.md for what each backend does once it
            # is there — the short version is that `webkitgtk` is the backend
            # to name for a tree without a flag, and that the Blink default
            # publishes one once it notices a screen reader.
            services.gnome.at-spi2-core.enable = lib.mkDefault true;
            # Screen sharing needs interfaces routed to a backend, not merely
            # a portal frontend running.
            programs.viewport.portals.enable = lib.mkDefault true;

            # The line the display manager shows under the session's name, so
            # it has to say which desktop this is: the backend is chosen per
            # machine and one comment for all five named the engine four of
            # them do not use. Worded as the PKGBUILDs word it.
            services.displayManager.sessionPackages = [
              (pkgs.writeTextFile {
                name = "viewport-session";
                destination = "/share/wayland-sessions/viewport.desktop";
                text = ''
                  [Desktop Entry]
                  Name=Viewport
                  Comment=Wayland compositor with a ${
                    {
                      cef = "CEF";
                      webkitgtk = "WebKitGTK";
                      chromium = "Chromium";
                      wpe = "WPE WebKit";
                      servoshell = "Servo";
                    }.${cfg.shellBackend}
                  } shell
                  Exec=${cfg.package}/bin/viewport${lib.optionalString (!cfg.userConfig) " --config ${configFile}"}
                  Type=Application
                '';
                passthru.providedSessions = [ "viewport" ];
              })
            ];
          };
        };
    };
}
