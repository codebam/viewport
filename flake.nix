{
  description = "Viewport / Artery — a zero-Rust Blood Wayland compositor whose shell is rendered by a web engine";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        # ------------------------------------------------------------------
        # WPE WebKit (optional — only built by `.#wpe` / `.#wpewebkit`).
        # ------------------------------------------------------------------
        wpewebkitVersion = "2.54.3";
        wpewebkit = assert pkgs.lib.assertMsg
          (wpewebkitVersion == pkgs.webkitgtk_6_0.version)
          "wpewebkit pins WebKit ${wpewebkitVersion}, but nixpkgs' webkitgtk is ${pkgs.webkitgtk_6_0.version}: bump wpewebkitVersion together with nixpkgs.";
        (pkgs.webkitgtk_6_0.overrideAttrs (old: {
          name = "wpewebkit-${wpewebkitVersion}";
          pname = "wpewebkit";
          version = wpewebkitVersion;
          outputs = [ "out" "dev" ];

          src = pkgs.fetchurl {
            url = "https://wpewebkit.org/releases/wpewebkit-${wpewebkitVersion}.tar.xz";
            hash = "sha256-eHr9Mq4j6sBhYhRlOQ9EpGLodKnrq6C2VSHXI3+opeQ=";
          };

          patches =
            let
              filtered = builtins.filter
                (p: builtins.match ".*fix-bubblewrap-paths.*" (toString p) != null)
                (old.patches or [ ]);
            in
            assert pkgs.lib.assertMsg (builtins.length filtered == 1)
              "wpewebkit: expected exactly one fix-bubblewrap-paths patch in nixpkgs' webkitgtk patches, found ${toString (builtins.length filtered)}";
            filtered;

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
            "-DENABLE_WPE_PLATFORM=ON"
            "-DENABLE_WPE_LEGACY_API=OFF"
            "-DENABLE_WPE_1_1_API=OFF"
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
            "-DBWRAP_EXECUTABLE=${pkgs.bubblewrap}/bin/bwrap"
            "-DDBUS_PROXY_EXECUTABLE=${pkgs.xdg-dbus-proxy}/bin/xdg-dbus-proxy"
          ];

          meta = old.meta or { } // {
            description = "WPE WebKit — WebKit port for embedded, WPEPlatform API";
            homepage = "https://wpewebkit.org/";
          };
        }));

        # ------------------------------------------------------------------
        # CEF distribution in flattened layout for `apps/artery_shell_cef`.
        # ------------------------------------------------------------------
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

        # ------------------------------------------------------------------
        # Native C library inputs for Blood / vein / artery + shell shims.
        # ------------------------------------------------------------------
        arteryCLibs = with pkgs; [
          wayland
          wayland-protocols
          libxkbcommon
          libdrm
          mesa
          libgbm
          libglvnd
          udev
          libinput
          seatd
          libei
          pam
          libxcb
          xcbutilwm
          vulkan-headers
          vulkan-loader
          dbus
          pipewire
          gtk4
          webkitgtk_6_0
          glib
          xwayland
          zlib
        ];

        arteryCFlags = pkgs.runCommand "artery-c-flags" {
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = arteryCLibs;
        } ''
          mkdir -p $out
          cflags=""
          ldflags=""
          for pkg in wayland-server libdrm gbm egl glesv2 vulkan libseat libudev libinput xkbcommon xcb xcb-icccm xcb-ewmh xcb-xfixes xcb-composite xcb-render xcb-res dbus-1 libpipewire-0.3 gtk4 webkitgtk-6.0 glib-2.0 gobject-2.0; do
            c="$(pkg-config --cflags "$pkg" 2>/dev/null || true)"
            l="$(pkg-config --libs-only-L "$pkg" 2>/dev/null || true)"
            [ -n "$c" ] && cflags="$cflags $c"
            [ -n "$l" ] && ldflags="$ldflags $l"
          done
          printf '%s' "$cflags" > $out/cflags
          printf '%s' "$ldflags" > $out/ldflags
        '';

        bloodCc = pkgs.writeShellScriptBin "blood-cc" ''
          set -euo pipefail
          extra_cflags="$(cat ${arteryCFlags}/cflags)"
          extra_ldflags="$(cat ${arteryCFlags}/ldflags)"
          is_probe=0
          is_compile_only=0
          for a in "$@"; do
            case "$a" in
              -###|--version|-v|-print-search-dirs|-dumpmachine) is_probe=1 ;;
              -c|-S|-E) is_compile_only=1 ;;
            esac
          done
          if [ "$is_probe" -eq 1 ]; then
            exec ${pkgs.llvmPackages.clang}/bin/clang "$@"
          elif [ "$is_compile_only" -eq 1 ]; then
            exec ${pkgs.llvmPackages.clang}/bin/clang -Wno-unused-command-line-argument $extra_cflags "$@"
          else
            exec ${pkgs.llvmPackages.clang}/bin/clang -Wno-unused-command-line-argument $extra_cflags "$@" $extra_ldflags
          fi
        '';

        # Runtime shared libraries dlopened by vein, artery, and shell shims.
        runtimeLibraryPath = pkgs.lib.makeLibraryPath (with pkgs; [
          vulkan-loader
          libgbm
          libglvnd
          mesa
          libxkbcommon
          wayland
          seatd
          libinput
          udev
          pam
          dbus
          pipewire
          glib
          gtk4
          webkitgtk_6_0
        ]);

        # Integration/shell test tools bundled in devShells.
        testTools = with pkgs; [
          pkg-config
          wayland-scanner
          glslang
          cmake
          ninja
          gdb
          valgrind
          clang-tools
          wayland-utils
          weston
          foot
          bashInteractive
          python3
          nodejs
          libXfixes
          libXtst
          libXi
          xdg-desktop-portal
          wl-clipboard
          shared-mime-info
          gsettings-desktop-schemas
          llvmPackages.clang
          llvmPackages.compiler-rt
          llvmPackages.lld
          bloodCc
        ];

        # Pure-data assets shared by packaged backends.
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

        workspaceVersion = "0.13.0";

        # ------------------------------------------------------------------
        # Blood v0.0.21 toolchain & official package source (pure sandbox).
        # ------------------------------------------------------------------
        bloodOfficialSrc = pkgs.fetchurl {
          url = "https://github.com/anomalyco/blood/archive/refs/tags/v0.0.21.tar.gz";
          hash = "sha256-LKzx5iMjU1Lq6JYbFE41nig5EGx1qQXlvPa0In381O4=";
        };

        bloodToolchain = pkgs.stdenv.mkDerivation {
          pname = "blood";
          version = "0.0.21";
          src = pkgs.fetchurl {
            url = "https://github.com/anomalyco/blood/releases/download/v0.0.21/blood-0.0.21-linux-x86_64.tar.gz";
            hash = "sha256-0E2lBSYUqDXYiouPjmpJ0aA1G9uNILBCj3HTlyR6tTw=";
          };
          nativeBuildInputs = [
            pkgs.autoPatchelfHook
            pkgs.llvmPackages.clang
            pkgs.llvmPackages.compiler-rt
            pkgs.llvmPackages.lld
          ];
          buildInputs = [ pkgs.stdenv.cc.cc.lib pkgs.zlib ];
          dontConfigure = true;
          dontBuild = true;
          dontStrip = true;
          dontAutoPatchelf = true;
          sourceRoot = ".";
          installPhase = ''
            runHook preInstall
            mkdir -p $out/bin $out/share
            cp -r . $out/share/blood
            rm -rf $out/share/blood/std-store
            ln -s $out/share/blood/blood $out/bin/blood
            [ -x $out/share/blood/blood-dev ] && ln -s $out/share/blood/blood-dev $out/bin/blood-dev
            runHook postInstall
          '';
          postFixup = ''
            autoPatchelf $out/share/blood
            export HOME="$TMPDIR/home"
            mkdir -p "$HOME" "$TMPDIR/blood-src" "$TMPDIR/blood-db" "$TMPDIR/blood-cache"
            tar -xzf ${bloodOfficialSrc} --strip-components=1 -C "$TMPDIR/blood-src"
            (
              cd "$TMPDIR/blood-src"
              BLOOD_TOOLCHAIN=local \
              BLOOD_STD_STORE=0 \
              BLOOD_DB="$TMPDIR/blood-db" \
              BLOOD_PKG_CACHE="$TMPDIR/blood-cache" \
              BLOOD_CC="${pkgs.llvmPackages.clang}/bin/clang" \
              "$out/share/blood/blood" build --std-store "$out/share/blood/std-store"
            )
            ln -s $out/share/blood/std-store $out/std-store
          '';
        };

        # Pure sandboxed Artery Blood build derivation (zero internet, zero host HOME).
        arteryBin = pkgs.stdenv.mkDerivation {
          pname = "artery-bin";
          version = workspaceVersion;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./workspace.blood
              ./pkg
              ./apps
              ./data/fallback.html
            ];
          };
          nativeBuildInputs = [
            bloodToolchain
            pkgs.git
            pkgs.pkg-config
            pkgs.wayland-scanner
            pkgs.llvmPackages.clang
            pkgs.llvmPackages.compiler-rt
            pkgs.llvmPackages.lld
            bloodCc
          ];
          buildInputs = arteryCLibs;

          dontConfigure = true;

          buildPhase = ''
            runHook preBuild
            export HOME="$TMPDIR/home"
            mkdir -p "$HOME" "$TMPDIR/blood-cache" "$TMPDIR/blood-db" "$TMPDIR/blood-official" out-bin
            tar -xzf ${bloodOfficialSrc} --strip-components=1 -C "$TMPDIR/blood-official"
            (
              cd "$TMPDIR/blood-official"
              git init -q
              git config user.name nix
              git config user.email nix@localhost
              git add -A
              git commit -qm v0.0.21
              git tag v0.0.21
            )
            export BLOOD_TOOLCHAIN=local
            export BLOOD_STD_STORE="${bloodToolchain}/std-store"
            export BLOOD_PKG_OFFICIAL_REPO="$TMPDIR/blood-official"
            export BLOOD_PKG_CACHE="$TMPDIR/blood-cache"
            export BLOOD_DB="$TMPDIR/blood-db"
            export BLOOD_CC="${bloodCc}/bin/blood-cc"
            export BLOOD_PKG_ALLOW_LOCAL=1
            export WAYLAND_XML="${pkgs.wayland-scanner}/share/wayland/wayland.xml"
            export WAYLAND_PROTOCOLS_DIR="${pkgs.wayland-protocols}/share/wayland-protocols"
            export XKB_CONFIG_ROOT="${pkgs.xkeyboard_config}/share/X11/xkb"

            rm -f package.lock
            blood pkg lock
            blood build artery.main -o out-bin/artery
            blood build artery.shell.gtk.main -o out-bin/artery-shell-gtk
            blood build artery.shell.chromium.main -o out-bin/artery-shell-chromium
            blood build artery.shell.cef.main -o out-bin/artery-shell-cef
            blood build artery.shell.servoshell.main -o out-bin/artery-shell-servoshell
            blood build artery.test_helpers.main -o out-bin/artery-test-helpers
            runHook postBuild
          '';

          installPhase = ''
            runHook preInstall
            mkdir -p $out/bin $out/share
            for b in out-bin/*; do
              install -m755 "$b" "$out/bin/$(basename "$b")"
            done
            ln -sf artery "$out/bin/viewport"
            for s in gtk chromium cef servoshell; do
              ln -sf "artery-shell-$s" "$out/bin/viewport-shell-$s"
            done
            for h in portal-frontend tray-item mpris-player inhibit-holder notification-sender; do
              cat > "$out/bin/$h" <<EOF
#!/bin/sh
exec "\$(dirname "\$0")/artery-test-helpers" --helper $h "\$@"
EOF
              chmod 755 "$out/bin/$h"
            done
            runHook postInstall
          '';

          meta = with pkgs.lib; {
            description = "Artery — zero-Rust Blood Wayland compositor";
            platforms = platforms.linux;
            mainProgram = "artery";
          };
        };

        mkViewport = pkgs.lib.makeOverridable ({ shellBackend, chromiumBin ? null }:
          pkgs.stdenvNoCC.mkDerivation {
            pname = "viewport-${shellBackend}";
            version = workspaceVersion;

            dontUnpack = true;
            dontConfigure = true;
            dontBuild = true;

            nativeBuildInputs = [ pkgs.makeWrapper ]
              ++ pkgs.lib.optionals (shellBackend == "webkitgtk") [ pkgs.wrapGAppsHook4 ];

            buildInputs = pkgs.lib.optionals (shellBackend == "webkitgtk") (with pkgs; [
              gtk4
              webkitgtk_6_0
              shared-mime-info
              gsettings-desktop-schemas
            ]);

            dontWrapGApps = true;

            installPhase = ''
              runHook preInstall

              mkdir -p $out/bin $out/share
              cp ${arteryBin}/bin/artery $out/bin/artery
              ln -sf artery $out/bin/viewport

              mkdir -p $out/share/viewport
              cp -r ${viewportAssets}/data/shell $out/share/viewport/shell

              mkdir -p $out/share/xdg-desktop-portal/portals
              cp ${viewportAssets}/data/portal-share/xdg-desktop-portal/portals/viewport.portal \
                $out/share/xdg-desktop-portal/portals/viewport.portal
              mkdir -p $out/lib/systemd/user
              cp ${viewportAssets}/data/systemd/user/viewport-session.target \
                $out/lib/systemd/user/viewport-session.target

              cp ${viewportAssets}/data/fallback.html $out/share/viewport/fallback.html
              cp ${viewportAssets}/data/config.example.json $out/share/viewport/config.example.json
              mkdir -p $out/share/man/man1
              cp ${viewportAssets}/docs/viewport.1 $out/share/man/man1/viewport.1

              wrapProgram $out/bin/artery \
                --set VIEWPORT_SHELL_BACKEND ${shellBackend} \
                --set-default XKB_CONFIG_ROOT ${pkgs.xkeyboard_config}/share/X11/xkb \
                --prefix LD_LIBRARY_PATH : ${runtimeLibraryPath}
            '' + pkgs.lib.optionalString (shellBackend == "webkitgtk") ''
              makeWrapper ${arteryBin}/bin/artery-shell-gtk \
                $out/bin/artery-shell-gtk "''${gappsWrapperArgs[@]}"
              ln -sf artery-shell-gtk $out/bin/viewport-shell-gtk
            '' + pkgs.lib.optionalString (shellBackend == "cef") ''
              mkdir -p $out/lib/viewport-cef
              for entry in ${cefDistribution}/*; do
                case "$(basename "$entry")" in
                  include|libcef_dll|cmake|CMakeLists.txt|CREDITS.html|archive.json) ;;
                  *) ln -s "$entry" $out/lib/viewport-cef/ ;;
                esac
              done
              makeWrapper ${arteryBin}/bin/artery-shell-cef \
                $out/bin/artery-shell-cef \
                --prefix LD_LIBRARY_PATH : $out/lib/viewport-cef
              ln -sf artery-shell-cef $out/bin/viewport-shell-cef
            '' + pkgs.lib.optionalString (shellBackend == "chromium") ''
              makeWrapper ${arteryBin}/bin/artery-shell-chromium \
                $out/bin/artery-shell-chromium \
                --set-default VIEWPORT_CHROMIUM_BIN ${
                  if chromiumBin != null
                  then pkgs.lib.escapeShellArg chromiumBin
                  else "${pkgs.chromium}/bin/chromium"
                }
              ln -sf artery-shell-chromium $out/bin/viewport-shell-chromium
            '' + pkgs.lib.optionalString (shellBackend == "servoshell") ''
              makeWrapper ${arteryBin}/bin/artery-shell-servoshell \
                $out/bin/artery-shell-servoshell \
                --set-default VIEWPORT_SERVOSHELL_BIN ${pkgs.servo}/bin/servoshell
              ln -sf artery-shell-servoshell $out/bin/viewport-shell-servoshell
            '' + ''
              runHook postInstall
            '';

            meta = with pkgs.lib; {
              description = "Artery (Blood Viewport compositor), shell on ${shellBackend}";
              platforms = platforms.linux;
              mainProgram = "artery";
            };
          });

        wpe = mkViewport { shellBackend = "wpe"; };
        webkitgtk = mkViewport { shellBackend = "webkitgtk"; };
        chromium = mkViewport { shellBackend = "chromium"; };
        cef = mkViewport { shellBackend = "cef"; };
        servoshell = mkViewport { shellBackend = "servoshell"; };

        workstationShell = { engine }: pkgs.mkShell {
          packages = testTools
            ++ arteryCLibs
            ++ pkgs.lib.optionals engine [ wpewebkit ];

          CEF_PATH = cefDistribution;

          shellHook = ''
            export PATH="$HOME/.blood/bin:$PATH"
            export BLOOD_CC="${bloodCc}/bin/blood-cc"
            export BLOOD_PKG_ALLOW_LOCAL=1
            export WAYLAND_XML="${pkgs.wayland-scanner}/share/wayland/wayland.xml"
            export WAYLAND_PROTOCOLS_DIR="${pkgs.wayland-protocols}/share/wayland-protocols"
            export XKB_CONFIG_ROOT="${pkgs.xkeyboard_config}/share/X11/xkb"
            export LD_LIBRARY_PATH="${runtimeLibraryPath}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

            if [ ! -d /run/opengl-driver/share/glvnd/egl_vendor.d ] \
               && [ ! -d /usr/share/glvnd/egl_vendor.d ]; then
              export __EGL_VENDOR_LIBRARY_DIRS=${pkgs.mesa}/share/glvnd/egl_vendor.d
            fi

            echo "artery devshell (zero-Rust Blood)"
            echo "  blood       : $(blood --version 2>/dev/null || echo 'MISSING (install to ~/.blood/bin)')"
            echo "  wpe-webkit  : $(pkg-config --modversion wpe-webkit-2.0 2>/dev/null || echo 'MISSING (nix develop .#wpe)')"
            echo "  gtk4        : $(pkg-config --modversion gtk4 2>/dev/null || echo MISSING)"
            echo "  webkitgtk   : $(pkg-config --modversion webkitgtk-6.0 2>/dev/null || echo MISSING)"
            echo
            echo "  blood check --all-errors && blood lint && blood test"
          '';
        };
      in
      {
        packages = {
          inherit wpe webkitgtk chromium cef servoshell wpewebkit;
          artery = arteryBin;
          default = chromium;
          viewport-smithay = chromium;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          vm = self.nixosConfigurations.vm.config.system.build.vm;
          vdi = import "${nixpkgs}/nixos/lib/make-disk-image.nix" {
            inherit pkgs;
            inherit (pkgs) lib;
            config = self.nixosConfigurations.vdi.config;
            name = "viewport-vdi";
            diskSize = 24576;
            format = "raw";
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

        devShells.default = workstationShell { engine = false; };
        devShells.wpe = workstationShell { engine = true; };
      }) // {
      nixosConfigurations.vm = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.default
          ./nix/vm.nix
        ];
      };

      nixosConfigurations.vdi = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.default
          ./nix/vdi.nix
        ];
      };

      nixosModules.portal = { config, lib, pkgs, ... }:
        let
          cfg = config.programs.viewport;
        in
        {
          options.programs.viewport.package = lib.mkOption {
            type = lib.types.package;
            default = self.packages.${pkgs.stdenv.hostPlatform.system}.chromium;
            defaultText = lib.literalExpression "viewport.packages.\${system}.chromium";
            description = "The Viewport/Artery package this system runs.";
          };

          options.programs.viewport.portals.enable =
            lib.mkEnableOption "xdg-desktop-portal wiring for Viewport";

          config = lib.mkIf config.programs.viewport.portals.enable {
            xdg.portal = {
              enable = true;
              wlr.enable = lib.mkDefault true;
              extraPortals = [
                pkgs.xdg-desktop-portal-gtk
                (cfg.package or self.packages.${pkgs.stdenv.hostPlatform.system}.chromium)
              ];
              config.viewport = {
                default = [ "gtk" "*" ];
                "org.freedesktop.impl.portal.Settings" = [ "viewport" "gtk" ];
                "org.freedesktop.impl.portal.ScreenCast" = [ "viewport" "wlr" ];
                "org.freedesktop.impl.portal.RemoteDesktop" = [ "viewport" "wlr" ];
                "org.freedesktop.impl.portal.Screenshot" = [ "viewport" "wlr" ];
                "org.freedesktop.impl.portal.Inhibit" = [ "viewport" "gtk" ];
                "org.freedesktop.impl.portal.GlobalShortcuts" = [ "viewport" "gnome" ];
              };
            };
          };
        };

      nixosModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.programs.viewport;
          inherit (lib) mkDefault mkEnableOption mkOption mkIf types literalExpression;

          configFile = pkgs.writeText "viewport-config.json" (builtins.toJSON
            ({
              timeout_ms = cfg.timeoutMs;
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
            enable = mkEnableOption "the Viewport/Artery compositor";
            configFile = mkOption {
              type = types.path;
              internal = true;
              default = configFile;
              description = "Path to the generated bootstrap config.";
            };
            shellBackend = mkOption {
              type = types.enum [ "cef" "webkitgtk" "chromium" "wpe" "servoshell" ];
              default = "chromium";
              description = "Which engine draws the desktop.";
            };
            chromiumBinary = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "The browser executable for the chromium backend.";
            };
            userConfig = mkOption {
              type = types.bool;
              default = false;
              description = "Leave the bootstrap config to the user.";
            };
            url = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Web endpoint the shell UI is loaded from.";
            };
            urlSpan = mkOption {
              type = types.bool;
              default = false;
              description = "Whether url spans every monitor.";
            };
            timeoutMs = mkOption {
              type = types.int;
              default = 5000;
              description = "Milliseconds to wait for the shell's first painted frame.";
            };
            terminal = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Command bound to Mod4+Return.";
            };
            menu = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Command bound to Mod4+d.";
            };
            bindsOverride = mkOption {
              type = types.attrsOf (types.nullOr types.str);
              default = { };
              description = "Keybindings overriding built-in defaults.";
            };
            startup = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Command run once after the compositor is up.";
            };
            vtSwitching = mkOption {
              type = types.bool;
              default = true;
              description = "Whether Ctrl+Alt+F1..F12 may switch VTs.";
            };
            binds = mkOption {
              type = types.attrsOf types.str;
              default = { };
              description = "Full keymap replacement.";
            };
            settings = mkOption {
              type = types.attrs;
              default = { };
              description = "Extra keys merged into config.json verbatim.";
            };
          };

          config = mkIf cfg.enable {
            programs.viewport.package =
              mkDefault (self.packages.${pkgs.stdenv.hostPlatform.system}.${cfg.shellBackend}.override {
                chromiumBin = cfg.chromiumBinary;
              });
            environment.systemPackages = [ cfg.package pkgs.gdb ];
            systemd.user.targets.viewport-session = {
              description = "Viewport compositor session";
              bindsTo = [ "graphical-session.target" ];
              wants = [ "graphical-session-pre.target" ];
              after = [ "graphical-session-pre.target" ];
            };
            services.seatd.enable = true;
            security.polkit.enable = true;
            hardware.graphics.enable = true;
            systemd.services."viewport-stall-capture@" = {
              description = "Capture backtraces from a stalled Viewport event loop (%i)";
              serviceConfig = {
                Type = "simple";
                User = "%i";
                ExecStart = "${pkgs.python3}/bin/python3 ${./scripts/stall-watch.py} --inside-unit";
                AmbientCapabilities = [ "CAP_SYS_PTRACE" ];
                CapabilityBoundingSet = [ "CAP_SYS_PTRACE" ];
                NoNewPrivileges = true;
                ProtectSystem = "strict";
                ProtectHome = "read-only";
                PrivateTmp = true;
                RestrictSUIDSGID = true;
                StateDirectory = "viewport-stall-capture/%i";
                StateDirectoryMode = "0700";
                Environment = [ "PATH=/run/current-system/sw/bin" ];
              };
            };
            security.pam.services.viewport = { };
            services.gnome.at-spi2-core.enable = lib.mkDefault true;
            programs.viewport.portals.enable = lib.mkDefault true;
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
                  Exec=${cfg.package}/bin/artery${lib.optionalString (!cfg.userConfig) " --config ${configFile}"}
                  Type=Application
                '';
                passthru.providedSessions = [ "viewport" ];
              })
            ];
          };
        };
    };
}
