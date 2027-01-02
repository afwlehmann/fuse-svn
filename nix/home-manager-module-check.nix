# Evaluates the Home Manager module against stand-ins for the Home Manager options it writes
# to, so it can be checked without depending on Home Manager itself.
{ self, pkgs }:
let
  inherit (pkgs) lib;

  # The stubs mirror Home Manager's own option schemas, which this repository does not own;
  # the permissive leaf types are therefore an upstream passthrough boundary.
  homeManagerStubs =
    { lib, ... }:
    {
      options = {
        assertions = lib.mkOption {
          type = lib.types.listOf lib.types.raw;
          default = [ ];
        };
        home = {
          packages = lib.mkOption {
            type = lib.types.listOf lib.types.package;
            default = [ ];
          };
          homeDirectory = lib.mkOption {
            type = lib.types.str;
            default = "/home/test";
          };
        };
        systemd.user.services = lib.mkOption {
          type = lib.types.attrsOf lib.types.raw;
          default = { };
        };
        launchd.agents = lib.mkOption {
          type = lib.types.attrsOf lib.types.raw;
          default = { };
        };
      };
    };

  evaluate =
    mounts:
    (lib.evalModules {
      modules = [
        homeManagerStubs
        (import ./home-manager-module.nix self)
        {
          _module.args.pkgs = pkgs;
          programs.fuse-svn = {
            enable = true;
            inherit mounts;
          };
        }
      ];
    }).config;

  valid = evaluate {
    trunk = {
      url = "https://svn.example.com/repo/trunk";
      mountPoint = "/home/test/svn/trunk";
      revision = 42;
      passwordFile = "/run/secrets/svn-password";
    };
  };

  clashing = evaluate {
    a = {
      url = "https://svn.example.com/a";
      mountPoint = "/home/test/svn";
    };
    b = {
      url = "https://svn.example.com/b";
      mountPoint = "/home/test/svn";
    };
  };

  sameName = evaluate {
    a = {
      url = "https://svn.example.com/a";
      mountPoint = "/home/test/a";
      displayName = "Company SVN";
    };
    b = {
      url = "https://svn.example.com/b";
      mountPoint = "/home/test/b";
      displayName = "Company SVN";
    };
  };

  custom = evaluate {
    docs = {
      url = "https://svn.example.com/docs";
      mountPoint = "/home/test/docs";
      displayName = "Team Docs (read-only)";
    };
  };

  failedAssertions = config: lib.filter (a: !a.assertion) config.assertions;

  unit =
    if pkgs.stdenv.hostPlatform.isLinux then
      valid.systemd.user.services."fuse-svn-trunk"
    else
      valid.launchd.agents."fuse-svn-trunk";
  customUnit =
    if pkgs.stdenv.hostPlatform.isLinux then
      custom.systemd.user.services."fuse-svn-docs"
    else
      custom.launchd.agents."fuse-svn-docs";

  launcherOf =
    service:
    if pkgs.stdenv.hostPlatform.isLinux then
      service.Service.ExecStart
    else
      lib.head service.config.ProgramArguments;
in
assert failedAssertions valid == [ ];
assert failedAssertions custom == [ ];
assert
  pkgs.stdenv.hostPlatform.isLinux
  || lib.hasSuffix "/bin/Team Docs (read-only)" (lib.head customUnit.config.ProgramArguments);
assert pkgs.stdenv.hostPlatform.isLinux || lib.length (failedAssertions sameName) == 1;
assert
  pkgs.stdenv.hostPlatform.isDarwin
  || lib.hasSuffix "-fuse-svn-docs/bin/fuse-svn-docs" customUnit.Service.ExecStart;
# macOS lists launch agents by executable name, so it must be the display name.
assert
  pkgs.stdenv.hostPlatform.isLinux
  || lib.hasSuffix "/bin/fuse-svn Mount (trunk)" (lib.head unit.config.ProgramArguments);
assert lib.length (failedAssertions clashing) == 1;
pkgs.runCommand "fuse-svn-home-manager-module-check" { } ''
  # The launchers must use the `mount` subcommand. Checked at build time, as reading them during
  # evaluation would be import-from-derivation.
  for launcher in ${
    lib.escapeShellArgs [
      (launcherOf unit)
      (launcherOf customUnit)
    ]
  }; do
    if ! grep -Eq '^exec [^ ]+/bin/fuse-svn mount ' "$launcher"; then
      echo "launcher does not run 'fuse-svn mount': $launcher" >&2
      exit 1
    fi
  done

  # Interpolating the unit forces its evaluation.
  echo ${
    lib.escapeShellArg (
      builtins.toJSON [
        unit
        customUnit
      ]
    )
  } > "$out"
''
