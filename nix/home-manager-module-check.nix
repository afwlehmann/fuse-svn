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

  failedAssertions = config: lib.filter (a: !a.assertion) config.assertions;

  unit =
    if pkgs.stdenv.hostPlatform.isLinux then
      valid.systemd.user.services."fuse-svn-trunk"
    else
      valid.launchd.agents."fuse-svn-trunk";
in
assert failedAssertions valid == [ ];
# macOS lists launch agents by executable name, so it must be the display name.
assert
  pkgs.stdenv.hostPlatform.isLinux
  || lib.hasSuffix "/bin/fuse-svn Mount (trunk)" (lib.head unit.config.ProgramArguments);
assert lib.length (failedAssertions clashing) == 1;
pkgs.runCommand "fuse-svn-home-manager-module-check" { } ''
  # Interpolating the unit forces its evaluation.
  echo ${lib.escapeShellArg (builtins.toJSON unit)} > "$out"
''
