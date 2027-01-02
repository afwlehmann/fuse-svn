# Home Manager module: declaratively mount Subversion locations with fuse-svn.
#
#   programs.fuse-svn = {
#     enable = true;
#     mounts.trunk = {
#       url = "https://svn.example.com/repo/trunk";
#       mountPoint = "/home/alice/svn/trunk";
#     };
#   };
#
# Each mount becomes a user service: a systemd user unit on Linux, a launchd agent on macOS.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.fuse-svn;
  inherit (pkgs.stdenv.hostPlatform) isLinux isDarwin system;

  absolutePath = lib.types.strMatching "/.+";
  # Durations as understood by the fuse-svn CLI, e.g. "10m", "2s", "1h 30m".
  duration = lib.types.strMatching "[0-9]+(ms|s|m|h|d)( [0-9]+(ms|s|m|h|d))*";

  mountModule = lib.types.submodule (
    { name, ... }:
    {
      options = {
        url = lib.mkOption {
          type = lib.types.strMatching "[a-z+]+://.+";
          example = "https://svn.example.com/repo/trunk";
          description = "Subversion URL (including any sub-path) to mount.";
        };
        mountPoint = lib.mkOption {
          type = absolutePath;
          example = "/home/alice/svn/trunk";
          description = "Absolute path of the mount point. It is created if missing.";
        };
        revision = lib.mkOption {
          type = lib.types.nullOr lib.types.ints.positive;
          default = null;
          description = "Revision to mount. `null` mounts HEAD as of service start.";
        };
        evictAfter = lib.mkOption {
          type = duration;
          default = "10m";
          description = "Free cached content of directories idle this long. `0s` disables eviction.";
        };
        batchWindow = lib.mkOption {
          type = duration;
          default = "2s";
          description = "A fetch this soon after the previous one, or after the last use of what that one fetched, continues the same recursive scan. `0s` fetches every directory on its own.";
        };
        maxBatchBytes = lib.mkOption {
          type = lib.types.ints.positive;
          default = 268435456;
          description = "Largest subtree, in bytes including its cached part, fetched in one go for a recursive scan.";
        };
        cacheDir = lib.mkOption {
          type = lib.types.nullOr absolutePath;
          default = null;
          description = "Cache directory. `null` uses the fuse-svn default (`$XDG_CACHE_HOME/fuse-svn`).";
        };
        username = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Subversion user name. `null` uses the credentials known to `svn`.";
        };
        passwordFile = lib.mkOption {
          type = lib.types.nullOr absolutePath;
          default = null;
          example = "/run/user/1000/secrets/svn-password";
          description = ''
            File whose first line is the Subversion password. It is handed to the service on
            standard input, so use a path outside the Nix store (the store is world-readable).
          '';
        };
        displayName = lib.mkOption {
          type = lib.types.strMatching "[^/:\n.-][^/:\n]*";
          default = "fuse-svn Mount (${name})";
          defaultText = lib.literalExpression ''"fuse-svn Mount (''${name})"'';
          example = "Company Trunk";
          description = ''
            Human-readable name of the mount. On macOS, System Settings lists a launch agent
            under the file name of its executable (General, Login Items & Extensions), so the
            launcher is installed under this name. No effect on Linux.
          '';
        };
        trustServerCert = lib.mkOption {
          type = lib.types.bool;
          default = false;
          description = "Accept untrusted server certificates.";
        };
        allowOther = lib.mkOption {
          type = lib.types.bool;
          default = false;
          description = "Allow other users to access the mount.";
        };
      };
    }
  );

  cliArguments =
    m:
    [
      m.url
      m.mountPoint
      "--evict-after"
      m.evictAfter
      "--batch-window"
      m.batchWindow
      "--max-batch-bytes"
      (toString m.maxBatchBytes)
    ]
    ++ lib.optionals (m.revision != null) [
      "--revision"
      (toString m.revision)
    ]
    ++ lib.optionals (m.cacheDir != null) [
      "--cache-dir"
      m.cacheDir
    ]
    ++ lib.optionals (m.username != null) [
      "--username"
      m.username
    ]
    ++ lib.optional (m.passwordFile != null) "--password-from-stdin"
    ++ lib.optional m.trustServerCert "--trust-server-cert"
    ++ lib.optional m.allowOther "--allow-other";

  # One launcher per mount, shared by systemd and launchd: creates the mount point, then runs
  # `fuse-svn mount` in the foreground with `svn` on PATH.
  # On macOS the executable is a copy named `exeName`: System Settings lists launch agents by
  # that file name. Elsewhere the script is used as is.
  launcher =
    name: m:
    let
      script = pkgs.writeShellApplication {
        name = "fuse-svn-${name}";
        runtimeInputs = [
          pkgs.coreutils
          pkgs.subversion
        ];
        text = ''
          mkdir -p ${lib.escapeShellArg m.mountPoint}
          exec ${lib.getExe cfg.package} mount ${lib.escapeShellArgs (cliArguments m)}
        '';
      };
      named = pkgs.runCommand "fuse-svn-${name}-launcher" { inherit (m) displayName; } ''
        install -Dm755 ${lib.getExe script} "$out/bin/$displayName"
      '';
    in
    if isDarwin then "${named}/bin/${m.displayName}" else lib.getExe script;

  serviceName = name: "fuse-svn-${name}";
  mountPoints = lib.mapAttrsToList (_: m: m.mountPoint) cfg.mounts;
  displayNames = lib.mapAttrsToList (_: m: m.displayName) cfg.mounts;
in
{
  options.programs.fuse-svn = {
    enable = lib.mkEnableOption "fuse-svn, a lean read-only FUSE filesystem for Subversion";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${system}.default;
      defaultText = lib.literalExpression "fuse-svn.packages.\${system}.default";
      description = "The fuse-svn package to use.";
    };
    mounts = lib.mkOption {
      type = lib.types.attrsOf mountModule;
      default = { };
      description = "Subversion locations to mount, keyed by a short name used in the service name.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = lib.length (lib.unique mountPoints) == lib.length mountPoints;
            message = "programs.fuse-svn.mounts: every mount needs a distinct mountPoint.";
          }
          {
            assertion = !isDarwin || lib.length (lib.unique displayNames) == lib.length displayNames;
            message = "programs.fuse-svn.mounts: on macOS every mount needs a distinct displayName.";
          }
        ];
        home.packages = [ cfg.package ];
      }

      (lib.mkIf isLinux {
        systemd.user.services = lib.mapAttrs' (
          name: m:
          lib.nameValuePair (serviceName name) {
            Unit = {
              Description = "fuse-svn mount of ${m.url}";
              After = [ "network-online.target" ];
            };
            Service = {
              ExecStart = launcher name m;
              Restart = "on-failure";
              RestartSec = 5;
              # fusermount3 comes from the system (setuid wrapper on NixOS, /usr/bin elsewhere).
              Environment = [ "PATH=/run/wrappers/bin:/usr/bin:/bin" ];
            }
            // lib.optionalAttrs (m.passwordFile != null) {
              StandardInput = "file:${m.passwordFile}";
            };
            Install.WantedBy = [ "default.target" ];
          }
        ) cfg.mounts;
      })

      (lib.mkIf isDarwin {
        launchd.agents = lib.mapAttrs' (
          name: m:
          lib.nameValuePair (serviceName name) {
            enable = true;
            config = {
              ProgramArguments = [ (launcher name m) ];
              RunAtLoad = true;
              KeepAlive = true;
              StandardOutPath = "${config.home.homeDirectory}/Library/Logs/${serviceName name}.log";
              StandardErrorPath = "${config.home.homeDirectory}/Library/Logs/${serviceName name}.log";
            }
            // lib.optionalAttrs (m.passwordFile != null) {
              StandardInPath = m.passwordFile;
            };
          }
        ) cfg.mounts;
      })
    ]
  );
}
