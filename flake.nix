{
  description = "SessionWiki - find, search, and read every AI coding session you've ever had";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: rec {
        sessionwiki = pkgs.rustPlatform.buildRustPackage {
          pname = "sessionwiki";
          inherit ((builtins.fromTOML (builtins.readFile ./Cargo.toml)).package) version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # nixpkgs links libsqlite3-sys against the system library
          buildInputs = [ pkgs.sqlite ];
          nativeCheckInputs = [ pkgs.git ];
          # The install.sh test needs network tooling unavailable in the sandbox.
          checkFlags = [ "--skip=a_successful_install_prints_no_curl_error" ];
          meta = {
            description = "Find, search, and read every AI coding session across Claude Code, Codex, and more";
            homepage = "https://github.com/youdie006/sessionwiki";
            license = pkgs.lib.licenses.mit;
            mainProgram = "sessionwiki";
          };
        };
        default = sessionwiki;
      });

      apps = forAll (pkgs: rec {
        sessionwiki = {
          type = "app";
          program = "${self.packages.${pkgs.system}.sessionwiki}/bin/sessionwiki";
        };
        default = sessionwiki;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.system}.sessionwiki ];
          packages = [ pkgs.rustfmt pkgs.clippy ];
        };
      });
    };
}
