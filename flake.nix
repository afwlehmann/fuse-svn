{
  description = "fuse-svn: lean, read-only FUSE filesystem for Subversion";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    git-hooks.url = "github:cachix/git-hooks.nix";
    git-hooks.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      git-hooks,
    }:
    let
      supportedSystems = [
        "x86_64-darwin"
        "aarch64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forEachSystem = nixpkgs.lib.genAttrs supportedSystems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      # Single source of truth for the package version.
      cargoPackage = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
    in
    {
      # Home Manager module: programs.fuse-svn (see README).
      homeManagerModules.default = import ./nix/home-manager-module.nix self;
      homeModules.default = self.homeManagerModules.default;

      checks = forEachSystem (system: {
        home-manager-module = import ./nix/home-manager-module-check.nix {
          inherit self;
          pkgs = pkgsFor system;
        };
        pre-commit-check = git-hooks.lib.${system}.run {
          src = ./.;
          # Hook manager: git-hooks.nix (installed by the dev shell's shellHook, run in CI via
          # `pre-commit run --all-files`). ripsecrets is the secret scan, locally and in CI.
          hooks = {
            nixfmt.enable = true;
            ripsecrets.enable = true;
            convco.enable = true;
            rustfmt.enable = true;
          };
        };
      });

      packages = forEachSystem (
        system:
        let
          pkgs = pkgsFor system;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = cargoPackage.name;
            inherit (cargoPackage) version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.installShellFiles ];
            postInstall = ''
              installManPage man/fuse-svn.1
            '';
            buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.fuse3 ];
            # Integration tests need a mounted FUSE device and svnadmin.
            doCheck = false;
            meta = {
              description = "Lean, read-only FUSE filesystem for Subversion";
              license = pkgs.lib.licenses.mit;
              mainProgram = "fuse-svn";
              platforms = pkgs.lib.platforms.unix;
            };
          };
        }
      );

      devShells = forEachSystem (
        system:
        let
          pkgs = pkgsFor system;
          inherit (self.checks.${system}.pre-commit-check) shellHook enabledPackages;
        in
        {
          default = pkgs.mkShell {
            inherit shellHook;
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.subversion
            ]
            # Without getBin, mkShell would pick the dev output, which lacks fusermount3.
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ (pkgs.lib.getBin pkgs.fuse3) ]
            ++ enabledPackages;
          };
        }
      );

      formatter = forEachSystem (system: (pkgsFor system).nixfmt);
    };
}
