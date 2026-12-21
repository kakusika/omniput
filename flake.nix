{
  description = "Origiri workspace - Rust, Slint, and Tomet";

  nixConfig = {
    extra-substituters = [
      "https://tomet.cachix.org"
      "https://origiri.cachix.org"
    ];
    extra-trusted-public-keys = [
      "tomet.cachix.org-1:9c/iO8Tb6YOM+3r55t12W3fOJK+66itPEaIe8Rs9MDw="
      "origiri.cachix.org-1:2q5+uUKUL1YJiZAvdPd7rVLb3S7TlxC1frhBIjao7Vo="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    #--- Rust ---
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";

    #--- Tool ---
    sisho.url = "github:tomet-lang/sisho";
  };

  outputs = inputs: import ./nix inputs;
}
