{
  description = "nod D1 distributed-build adapter fixture";

  outputs = { self }:
  let
    mk = name: script: builtins.derivation {
      inherit name;
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" script ];
    };

    leaf = mk "d1-leaf" ''
      echo "leaf-payload" > "$out"
    '';

    parent = builtins.derivation {
      name = "d1-parent";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        IFS= read -r payload < ${leaf}
        printf "%s|parent\n" "$payload" > "$out"
      '' ];
    };

    multi = builtins.derivation {
      name = "d1-multi";
      system = "x86_64-linux";
      builder = "/bin/sh";
      outputs = [ "out" "dev" ];
      args = [ "-c" ''
        echo "out-payload" > "$out"
        echo "dev-payload" > "$dev"
      '' ];
    };

    multiDevParent = builtins.derivation {
      name = "d1-multi-dev-parent";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        IFS= read -r payload < ${multi.dev}
        printf "%s|uses-dev\n" "$payload" > "$out"
      '' ];
    };

    fod = builtins.derivation {
      name = "d1-fod";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        printf "fixed-output\n" > "$out"
      '' ];
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = "sha256-A+ISN7Jk2qS33GvFraHCS6nWRqKXIMMdHAqwnMWwOGc=";
    };

    feat = builtins.derivation {
      name = "d1-feat";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        echo "feat-payload" > "$out"
      '' ];
      requiredSystemFeatures = [ "big-parallel" "kvm" ];
    };

    ifdData = mk "d1-ifd-data" ''
      echo "ifd-payload" > "$out"
    '';

    ifd = builtins.derivation {
      name = "d1-ifd";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        printf "%s" "${builtins.readFile ifdData}" > "$out"
      '' ];
    };

    impureDrv = builtins.derivation {
      name = "d1-impure-drv";
      system = "x86_64-linux";
      builder = "/bin/sh";
      __impure = true;
      args = [ "-c" ''
        echo "impure-drv-payload" > "$out"
      '' ];
    };

    ca = builtins.derivation {
      name = "d1-ca";
      system = "x86_64-linux";
      builder = "/bin/sh";
      outputs = [ "out" ];
      __contentAddressed = true;
      outputHashMode = "recursive";
      outputHashAlgo = "sha256";
      args = [ "-c" ''
        echo "ca-payload" > "$out"
      '' ];
    };

    impureEnv = builtins.derivation {
      name = "d1-impure-env";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        echo "${builtins.getEnv "HOME"}" > "$out"
      '' ];
    };

    graph = builtins.derivation {
      name = "d1-graph";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        IFS= read -r payload < ${parent}
        printf "%s|graph\n" "$payload" > "$out"
      '' ];
    };
  in {
    packages.x86_64-linux = {
      inherit leaf parent multi multiDevParent fod feat ifd impureDrv ca impureEnv graph;
    };
    inherit leaf parent multi multiDevParent fod feat ifd impureDrv ca impureEnv graph;
  };
}
