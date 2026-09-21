{
  description = "Flake for ktest kernel builds";

  inputs = {
    host.url = "git+file:///etc/nixos";

    nixpkgs.follows = "host/nixpkgs";
    utils.url = "github:numtide/flake-utils";
    src.url = "https://evilpiepirate.org/git/bcachefs.git";
    src.flake = false;
    buildRoot.url = "path:dummy-kernel-build";
    buildRoot.flake = false;
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, utils, src,
              buildRoot,
              nixpkgs, rust-overlay, ... }:

    utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };


        ## TODO plumb kernel version automatically in to builds.
        preBuiltKernel = pkgs.callPackage ./kernel_install.nix {
                            inherit src buildRoot;
                          };
        srcBuildKernel =  pkgs.buildLinux { inherit src; };

	rustToolchain = pkgs.rust-bin.stable."1.95.0".default.override {
          extensions = [ "rust-src" ];
        };
      in {
        packages = {
          inherit preBuiltKernel srcBuildKernel;
          default = if (import buildRoot).isPreBuilt then preBuiltKernel else srcBuildKernel;
        };
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            e2fsprogs
            wget
            socat
            brotli
            clang
            bison
            gcc
            gnumake
            flex
            bc
            elfutils
            qemu
            minicom
            socat
            vde2
            virtiofsd
            rust-bindgen
            openssl
            rustToolchain
          ];
        };
    });
}
