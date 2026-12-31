# Nod device profile NixOS module (ADR-097, M2.3).
#
# This module maps one digest-pinned container image plus environment, ports,
# volumes and restart settings to a complete NixOS system. It is a pure
# NixOS module: evaluation needs no nod-specific tools and the rendered
# configuration uses upstream `virtualisation.oci-containers` with Podman.
# Off by default; disabled hosts produce no settings and an unchanged toplevel.
{
  lib,
  config,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;

  cfg = config.nod.deviceProfile;

  inNixStore =
    value:
    let
      text = toString value;
    in
    text == "/nix/store" || lib.hasPrefix "/nix/store/" text;

  underPath = base: value: value == base || lib.hasPrefix "${base}/" value;

  # Runtime paths are plain strings: a Nix path literal would copy the secret
  # into the store, so the option type rejects paths and the assertion below
  # rejects store paths written as strings.
  runtimePathType = types.strMatching "^/[A-Za-z0-9._/-]+$";

  # Registry part of an image name, used for the registryAuth.registry default.
  imageRegistry = builtins.head (lib.splitString "/" cfg.image.name);

  labelRe = "[a-z0-9]([a-z0-9-]*[a-z0-9])?";
  pathSegmentRe = "[a-z0-9]+([._-][a-z0-9]+)*";

  validRegistryPort =
    text:
    let
      match = builtins.match "[0-9]{1,5}" text;
      port = if match == null then 0 else lib.toInt text;
    in
    match != null && port >= 1 && port <= 65535;

  validImageName =
    name:
    let
      parts = lib.splitString "/" name;
      registry = builtins.head parts;
      repositoryParts = builtins.tail parts;
      registryParts = lib.splitString ":" registry;
      host = builtins.head registryParts;
      hasPort = builtins.length registryParts == 2;
      extraColons = builtins.length registryParts > 2;
      port = if hasPort then builtins.elemAt registryParts 1 else "0";
      dottedHost = builtins.match "${labelRe}(\\.${labelRe})+" host != null;
      labelHost = builtins.match labelRe host != null;
      hostOk =
        if host == "localhost" then
          true
        else if hasPort then
          dottedHost || labelHost
        else
          dottedHost;
      portOk = !hasPort || validRegistryPort port;
      pathOk =
        repositoryParts != [ ]
        && builtins.all (segment: builtins.match pathSegmentRe segment != null) repositoryParts;
      length = builtins.stringLength name;
    in
    length > 0 && length <= 255 && !extraColons && hostOk && portOk && pathOk;

  validTag = tag: builtins.match "[A-Za-z0-9_][A-Za-z0-9._-]{0,127}" tag != null;
  validDigest = digest: builtins.match "sha256:[0-9a-f]{64}" digest != null;
  validEnvKey = key: builtins.match "[A-Za-z_][A-Za-z0-9_]*" key != null;
  validContainerName = name: builtins.match "[a-z]([a-z0-9-]{0,30}[a-z0-9])?" name != null;
  validVolumeName = name: builtins.match "[a-z][a-z0-9_-]{0,62}" name != null;

  validIpv4 =
    address:
    let
      octets = lib.splitString "." address;
    in
    builtins.length octets == 4
    && builtins.all (
      octet:
      let
        match = builtins.match "(0|[1-9][0-9]{0,2})" octet;
      in
      match != null && lib.toInt octet <= 255
    ) octets;

  portHost = port: if port.host != null then port.host else port.container;

  portString =
    port:
    "${port.address}:${toString (portHost port)}:${toString port.container}"
    + lib.optionalString (port.protocol == "udp") "/udp";

  volumeString =
    containerName: volumeName: volume:
    "${cfg.stateDir}/${containerName}/${volumeName}:${volume.path}"
    + lib.optionalString volume.readOnly ":ro";

  imageRef =
    if cfg.image.archive != null then
      "${cfg.image.name}:${if cfg.image.tag == null then "" else cfg.image.tag}"
    else
      "${cfg.image.name}@${if cfg.image.digest == null then "" else cfg.image.digest}";

  loginConfig =
    if cfg.registryAuth == null then
      { }
    else
      {
        login = {
          inherit (cfg.registryAuth) registry username passwordFile;
        };
      };

  mkContainer =
    name: container:
    {
      image = imageRef;
      imageFile = cfg.image.archive;
      pull = if cfg.image.archive != null then "never" else "missing";
      cmd = if container.command == null then [ ] else container.command;
      entrypoint = container.entrypoint;
      environment = cfg.environment;
      environmentFiles = cfg.environmentFiles;
      ports = map portString container.ports;
      volumes = lib.mapAttrsToList (volumeName: volumeString name volumeName) container.volumes;
      user =
        if container.user == null then
          null
        else
          "${toString container.user.uid}:${toString container.user.gid}";
      networks = if container.network == "bridge" then [ ] else [ container.network ];
      extraOptions = lib.optional (
        container.resources.memoryMiB != null
      ) "--memory=${toString container.resources.memoryMiB}m";
    }
    // loginConfig;

  mkRestart =
    container:
    {
      serviceConfig = {
        Restart = lib.mkOverride 90 (
          {
            always = "always";
            on-failure = "on-failure";
            never = "no";
          }
          .${container.restart}
        );
        # A hanging image pull must fail the unit instead of hanging the
        # system switch forever (ADR-098).
        TimeoutStartSec = lib.mkOverride 90 (
          toString container.health.startTimeoutSecs
        );
      }
      // lib.optionalAttrs (container.restart != "never") {
        RestartSec = "2s";
        RestartSteps = 6;
        RestartMaxDelaySec = "60s";
      };
    }
    // lib.optionalAttrs (container.restart != "never") {
      startLimitIntervalSec = 0;
    };

  publishedTcpPorts = container: lib.filter (port: port.protocol == "tcp") container.ports;
  publishedTcpHostPorts = container: map portHost (publishedTcpPorts container);
  firstPublishedTcpPort =
    container:
    let
      ports = publishedTcpPorts container;
    in
    if ports == [ ] then null else portHost (builtins.head ports);

  httpEffectivePort =
    container:
    if container.health.http == null then
      null
    else if container.health.http.port != null then
      container.health.http.port
    else
      firstPublishedTcpPort container;

  httpAddress =
    container:
    let
      port = httpEffectivePort container;
      matching = lib.findFirst (
        entry: port != null && portHost entry == port
      ) null (publishedTcpPorts container);
      address = if matching == null then "127.0.0.1" else matching.address;
    in
    if address == "0.0.0.0" || lib.hasPrefix "127." address then "127.0.0.1" else address;

  httpUrl =
    container:
    let
      port = httpEffectivePort container;
    in
    "http://${httpAddress container}:${toString (if port == null then 0 else port)}${container.health.http.path}";

  healthAssertions =
    name: container:
    let
      h = container.health;
      base = "nod.deviceProfile.containers.${name}.health";
      httpBase = "${base}.http";
      tcpBase = "${base}.tcpPort";
      httpPort = httpEffectivePort container;
    in
    lib.optionals (h.enable && h.http != null) (
      (
        if container.network == "none" then
          [
            {
              assertion = false;
              message = "${httpBase} is not allowed when nod.deviceProfile.containers.${name}.network = \"none\"";
            }
          ]
        else
          [ ]
      )
      ++ (
        if container.network == "host" then
          [
            {
              assertion = h.http.port != null;
              message = "${httpBase}.port is required when nod.deviceProfile.containers.${name}.network = \"host\"";
            }
          ]
        else
          [
            {
              assertion = httpPort != null && builtins.elem httpPort (publishedTcpHostPorts container);
              message = "${httpBase} requires a published TCP port or network = \"host\" (set ${httpBase}.port or publish a TCP host port)";
            }
          ]
      )
    )
    ++ lib.optionals (h.enable && h.tcpPort != null) (
      (
        if container.network == "none" then
          [
            {
              assertion = false;
              message = "${tcpBase} is not allowed when nod.deviceProfile.containers.${name}.network = \"none\"";
            }
          ]
        else
          [ ]
      )
      ++ (
        if container.network == "host" then
          [ ]
        else
          [
            {
              assertion = builtins.elem h.tcpPort (publishedTcpHostPorts container);
              message = "${tcpBase} requires a published TCP port or network = \"host\"";
            }
          ]
      )
    );

  healthHttpProbes = lib.concatLists (
    lib.mapAttrsToList (
      name: container:
      lib.optionals (container.health.enable && container.health.http != null) [
        {
          url = httpUrl container;
          expectedStatus = container.health.http.expectedStatus;
        }
      ]
    ) cfg.containers
  );

  healthTcpPorts = lib.concatLists (
    lib.mapAttrsToList (
      name: container:
      lib.optionals (container.health.enable && container.health.tcpPort != null) [
        container.health.tcpPort
      ]
    ) cfg.containers
  );

  healthOrigins = lib.foldl' (acc: item: acc // item) { } (
    lib.concatLists (
      lib.mapAttrsToList (
        name: container:
        let
          base = "nod.deviceProfile.containers.${name}";
          h = container.health;
        in
        [
          { "podman-${name}.service" = base; }
        ]
        ++ lib.optional (h.enable && h.http != null) {
          "http ${httpUrl container}" = "${base}.health.http";
        }
        ++ lib.optional (h.enable && h.tcpPort != null) {
          "tcp port ${toString h.tcpPort}" = "${base}.health.tcpPort";
        }
      ) cfg.containers
    )
  );

  maxStartupSecs = lib.foldl' (
    acc: name:
    let
      h = cfg.containers.${name}.health;
    in
    if h.enable then lib.max acc h.startupSecs else acc
  ) 0 (builtins.attrNames cfg.containers);

  podmanUnits = map (name: "podman-${name}.service") (builtins.attrNames cfg.containers);

  volumeOwner = container: {
    uid = if container.user == null then 0 else container.user.uid;
    gid = if container.user == null then 0 else container.user.gid;
  };

  tmpfilesForContainer =
    name: container:
    [ "d ${cfg.stateDir}/${name} 0755 root root -" ]
    ++ lib.mapAttrsToList (
      volumeName: _:
      let
        owner = volumeOwner container;
      in
      "d ${cfg.stateDir}/${name}/${volumeName} 0750 ${toString owner.uid} ${toString owner.gid} -"
    ) container.volumes;

  environmentAssertions = lib.mapAttrsToList (key: _: {
    assertion = validEnvKey key;
    message = "nod.deviceProfile.environment.\"${key}\" must match ^[A-Za-z_][A-Za-z0-9_]*$";
  }) cfg.environment;

  containerAssertions = lib.concatLists (
    lib.mapAttrsToList (
      name: container:
      [
        {
          assertion = validContainerName name;
          message = "nod.deviceProfile.containers.\"${name}\" is not a valid container name (must match ^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$)";
        }
        {
          assertion = container.network == "bridge" || container.ports == [ ];
          message = "nod.deviceProfile.containers.${name}.ports requires nod.deviceProfile.containers.${name}.network = \"bridge\"";
        }
        {
          assertion = builtins.all (port: validIpv4 port.address) container.ports;
          message = "nod.deviceProfile.containers.${name}.ports address must be an IPv4 literal such as 127.0.0.1";
        }
        {
          assertion =
            let
              keys = map (port: "${port.address}:${toString (portHost port)}:${port.protocol}") container.ports;
            in
            builtins.length keys == builtins.length (lib.unique keys);
          message = "nod.deviceProfile.containers.${name}.ports must not duplicate address, host port and protocol";
        }
        {
          assertion =
            let
              paths = lib.mapAttrsToList (_: volume: volume.path) container.volumes;
            in
            builtins.length paths == builtins.length (lib.unique paths);
          message = "nod.deviceProfile.containers.${name}.volumes must use unique container paths";
        }
      ]
      ++ lib.mapAttrsToList (volumeName: _: {
        assertion = validVolumeName volumeName;
        message = "nod.deviceProfile.containers.${name}.volumes.\"${volumeName}\" is not a valid volume name (must match ^[a-z][a-z0-9_-]{0,62}$)";
      }) container.volumes
      ++ healthAssertions name container
    ) cfg.containers
  );
in
{
  options.nod.deviceProfile = {
    enable = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Enable the device profile: turn one digest-pinned container image plus
        environment, ports, volumes and restart settings into a complete
        NixOS system managed by Podman through upstream
        `virtualisation.oci-containers`. Off by default; disabled hosts have
        no profile settings and an unchanged toplevel.
      '';
    };

    image = mkOption {
      type = types.submodule {
        options = {
          name = mkOption {
            type = types.str;
            default = "";
            description = ''
              Fully qualified lowercase image name without tag or digest:
              `<registry>/<repository>` (for example
              `registry.example.org/team/app`). The registry part is
              `localhost[:port]`, a dotted domain with optional port, or
              `host:port`.
            '';
          };

          tag = mkOption {
            type = types.nullOr types.str;
            default = null;
            description = ''
              Image tag metadata (Docker tag grammar). It is not part of the
              pulled image reference: pulled images are pinned by digest.
              Required in archive mode, where the archive is loaded as
              `<name>:<tag>`.
            '';
          };

          digest = mkOption {
            type = types.nullOr types.str;
            default = null;
            description = ''
              Pinned image digest (`sha256:<64 lowercase hex>`). Required
              unless `archive` is set; exactly one of `digest` and `archive`
              must be given. Obtain it with
              `skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>`.
            '';
          };

          archive = mkOption {
            type = types.nullOr types.pathInStore;
            default = null;
            description = ''
              In-store OCI/docker archive to load on the device instead of
              pulling from a registry. Enables archive mode: the image is
              loaded from the store, `pull = "never"` and `tag` is required.
              Exactly one of `digest` and `archive` must be given.
            '';
            apply = value: if value == null then null else toString value;
          };
        };
      };
      default = { };
      description = ''
        Container image reference and delivery mode.
      '';
    };

    registryAuth = mkOption {
      type = types.nullOr (
        types.submodule {
          options = {
            registry = mkOption {
              type = types.str;
              default = imageRegistry;
              defaultText = lib.literalExpression "registry part of nod.deviceProfile.image.name";
              description = ''
                Registry to log in to. Defaults to the registry part of
                `image.name`.
              '';
            };

            username = mkOption {
              type = types.str;
              description = ''
                Registry username (not secret).
              '';
            };

            passwordFile = mkOption {
              type = runtimePathType;
              description = ''
                Runtime path string to a file containing the registry
                password (for example a sops/agenix path or a file created at
                boot). Must be absolute, use only safe path characters, not
                be under `/nix/store`, and not be a Nix path literal. The
                password is read at service start and never enters the Nix
                store, evaluation or logs.
              '';
            };
          };
        }
      );
      default = null;
      description = ''
        Optional registry login for pulled images. Not allowed in archive
        mode. Credentials are supplied as paths/strings at runtime.
      '';
    };

    environment = mkOption {
      type = types.attrsOf types.str;
      default = { };
      description = ''
        Non-secret environment variables applied to every profile container.
        Keys must match `^[A-Za-z_][A-Za-z0-9_]*$`. Values appear in the Nix
        store, unit and discovery output; put secrets in `environmentFiles`.
      '';
    };

    environmentFiles = mkOption {
      type = types.listOf runtimePathType;
      default = [ ];
      description = ''
        Runtime environment files applied to every profile container. Each
        entry is a runtime path string (absolute, safe characters, not under
        `/nix/store`; Nix path literals are rejected), such as
        `/run/secrets/app.env`. Use any secret backend that materializes the
        file at runtime.
      '';
    };

    stateDir = mkOption {
      type = types.strMatching "^/[A-Za-z0-9._/-]*$";
      default = "/var/lib/nod-profile";
      description = ''
        Host state directory for profile container volumes. Must match
        `^/[A-Za-z0-9._/-]+$`, must not be `/`, and must not be under
        `/nix/store` or `/var/lib/nod`. tmpfiles creates the directory (0755
        root), per-container directories (0755 root) and volume directories
        (0750, owned by the container user or root).
      '';
    };

    containers = mkOption {
      type = types.attrsOf (
        types.submodule {
          options = {
            command = mkOption {
              type = types.nullOr (types.listOf types.str);
              default = null;
              description = ''
                Arguments passed to the image entrypoint. Null uses the image
                default command.
              '';
            };

            entrypoint = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = ''
                Override the image entrypoint. Null uses the image default.
              '';
            };

            ports = mkOption {
              type = types.listOf (
                types.submodule {
                  options = {
                    container = mkOption {
                      type = types.port;
                      description = ''
                        Container port to publish.
                      '';
                    };

                    host = mkOption {
                      type = types.nullOr types.port;
                      default = null;
                      description = ''
                        Host port to publish on. Null uses `container`.
                      '';
                    };

                    protocol = mkOption {
                      type = types.enum [
                        "tcp"
                        "udp"
                      ];
                      default = "tcp";
                      description = ''
                        Published port protocol.
                      '';
                    };

                    address = mkOption {
                      type = types.str;
                      default = "127.0.0.1";
                      description = ''
                        Host IPv4 address to bind. Defaults to loopback
                        `127.0.0.1`, so publishing a port does not expose it on
                        the network by default. Publishing never changes
                        `networking.firewall`.
                      '';
                    };
                  };
                }
              );
              default = [ ];
              description = ''
                Published ports. Only allowed with `network = "bridge"`;
                never modifies the host firewall.
              '';
            };

            volumes = mkOption {
              type = types.attrsOf (
                types.submodule {
                  options = {
                    path = mkOption {
                      type = types.strMatching "^/[^:]+$";
                      description = ''
                        Absolute container path, not `/`, without `:`. The
                        host directory is `<stateDir>/<container>/<volume>`.
                      '';
                    };

                    readOnly = mkOption {
                      type = types.bool;
                      default = false;
                      description = ''
                        Mount the volume read-only inside the container (`:ro`).
                      '';
                    };
                  };
                }
              );
              default = { };
              description = ''
                Named persistent volumes. Volume names must match
                `^[a-z][a-z0-9_-]{0,62}$`; container paths must be unique per
                container. Each volume is backed by
                `<stateDir>/<container>/<volume>` (0750, owned by the
                container user or root).
              '';
            };

            user = mkOption {
              type = types.nullOr (
                types.submodule {
                  options = {
                    uid = mkOption {
                      type = types.ints.between 0 4294967294;
                      description = ''
                        Numeric container UID.
                      '';
                    };

                    gid = mkOption {
                      type = types.ints.between 0 4294967294;
                      description = ''
                        Numeric container GID.
                      '';
                    };
                  };
                }
              );
              default = null;
              description = ''
                Numeric container user (`uid:gid`). Null runs as the image
                default (root).
              '';
            };

            network = mkOption {
              type = types.enum [
                "bridge"
                "host"
                "none"
              ];
              default = "bridge";
              description = ''
                Container network mode. `bridge` uses Podman's default bridge
                network and permits published ports; `host` and `none` do not
                accept `ports`.
              '';
            };

            restart = mkOption {
              type = types.enum [
                "always"
                "on-failure"
                "never"
              ];
              default = "always";
              description = ''
                systemd restart policy for `podman-<name>.service`.
                `always` and `on-failure` retry without giving up
                (`RestartSec=2s`, `RestartSteps=6`, `RestartMaxDelaySec=60s`,
                `StartLimitIntervalSec=0`); `never` disables restart and
                backoff. Health detection and rollback are M2.4.
              '';
            };

            resources = mkOption {
              type = types.submodule {
                options = {
                  memoryMiB = mkOption {
                    type = types.nullOr (types.ints.between 16 1048576);
                    default = null;
                    description = ''
                      Optional container memory limit in MiB, passed as
                      `--memory=<n>m`.
                    '';
                  };
                };
              };
              default = { };
              description = ''
                Resource limits.
              '';
            };

            health = mkOption {
              type = types.submodule {
                options = {
                  enable = mkOption {
                    type = types.bool;
                    default = true;
                    description = ''
                      Map container health to the host health checks (ADR-098).
                      Liveness (`podman-<name>.service` in required units) and
                      the finite start timeout always apply; disabling health
                      removes the HTTP/TCP readiness checks and settle
                      contribution.
                    '';
                  };

                  http = mkOption {
                    type = types.nullOr (
                      types.submodule {
                        options = {
                          path = mkOption {
                            type = types.strMatching "^/[^[:space:]]*$";
                            default = "/";
                            description = ''
                              HTTP path to probe on the published host port.
                            '';
                          };

                          port = mkOption {
                            type = types.nullOr types.port;
                            default = null;
                            description = ''
                              Host port to probe. Null uses the container's
                              first published TCP host port.
                            '';
                          };

                          expectedStatus = mkOption {
                            type = types.ints.between 100 599;
                            default = 200;
                            description = ''
                              Expected HTTP status code.
                            '';
                          };
                        };
                      }
                    );
                    default = null;
                    description = ''
                      Optional readiness HTTP probe mapped to
                      `nod.healthChecks.httpProbes`.
                    '';
                  };

                  tcpPort = mkOption {
                    type = types.nullOr types.port;
                    default = null;
                    description = ''
                      Optional host TCP port that must listen, mapped to
                      `nod.healthChecks.tcpPorts`.
                    '';
                  };

                  startupSecs = mkOption {
                    type = types.ints.between 0 3600;
                    default = 30;
                    description = ''
                      Startup settle allowance for this container. The profile
                      sets `nod.healthChecks.settleSecs` (mkDefault) to the
                      maximum across containers.
                    '';
                  };

                  startTimeoutSecs = mkOption {
                    type = types.ints.between 1 3600;
                    default = 300;
                    description = ''
                      Finite systemd `TimeoutStartSec` for
                      `podman-<name>.service` at `mkOverride 90`, so a hanging
                      image pull fails instead of blocking the switch.
                    '';
                  };
                };
              };
              default = { };
              description = ''
                Container health mapping (ADR-098): liveness unit, optional
                HTTP/TCP readiness probe, startup settle allowance and finite
                start timeout.
              '';
            };
          };
        }
      );
      default = { };
      description = ''
        Containers to run as `podman-<name>.service` units. Container names
        must match `^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$`. At least one container
        is required when enabled.
      '';
    };
  };

  config = lib.mkMerge [
    {
      assertions = [
        {
          assertion = cfg.enable || cfg.containers == { };
          message = "nod.deviceProfile.containers is set while nod.deviceProfile.enable = false; set nod.deviceProfile.enable = true to activate the profile";
        }
      ];
    }

    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = validImageName cfg.image.name;
          message = "nod.deviceProfile.image.name must be a fully qualified lowercase image name without tag or digest (registry/repository, max 255 characters)";
        }
        {
          assertion = cfg.image.digest != null || cfg.image.archive != null;
          message = "nod.deviceProfile.image.digest is required unless nod.deviceProfile.image.archive is set (pin a sha256 digest, for example from: skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>)";
        }
        {
          assertion = !(cfg.image.digest != null && cfg.image.archive != null);
          message = "nod.deviceProfile.image must not set both digest and archive";
        }
        {
          assertion = cfg.image.digest == null || validDigest cfg.image.digest;
          message = "nod.deviceProfile.image.digest must be sha256:<64 lowercase hex> (for example from: skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>)";
        }
        {
          assertion = cfg.image.tag == null || validTag cfg.image.tag;
          message = "nod.deviceProfile.image.tag must match Docker tag grammar ^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$";
        }
        {
          assertion = cfg.image.archive == null || cfg.image.tag != null;
          message = "nod.deviceProfile.image.tag is required when nod.deviceProfile.image.archive is set (the archive is loaded as <name>:<tag>)";
        }
        {
          assertion = cfg.image.archive == null || cfg.registryAuth == null;
          message = "nod.deviceProfile.registryAuth is not allowed when nod.deviceProfile.image.archive is set (archive images are loaded from the store, not pulled from a registry)";
        }
        {
          assertion = cfg.registryAuth == null || !inNixStore cfg.registryAuth.passwordFile;
          message = "nod.deviceProfile.registryAuth.passwordFile must not point into /nix/store (use a runtime secret path such as /run/secrets/registry-password)";
        }
        {
          assertion = !(lib.any inNixStore cfg.environmentFiles);
          message = "nod.deviceProfile.environmentFiles must not point into /nix/store (use runtime secret paths such as /run/secrets/app.env)";
        }
        {
          assertion = cfg.stateDir != "/" && builtins.match "^/[A-Za-z0-9._/-]+$" cfg.stateDir != null;
          message = "nod.deviceProfile.stateDir must match ^/[A-Za-z0-9._/-]+$ and must not be \"/\" (choose a dedicated directory such as /var/lib/nod-profile)";
        }
        {
          assertion = !inNixStore cfg.stateDir;
          message = "nod.deviceProfile.stateDir must not be under /nix/store (profile state is runtime data, not store content)";
        }
        {
          assertion = !underPath "/var/lib/nod" cfg.stateDir;
          message = "nod.deviceProfile.stateDir must not be under /var/lib/nod (the nod daemon owns that directory; use a separate path such as /var/lib/nod-profile)";
        }
        {
          assertion = cfg.containers != { };
          message = "nod.deviceProfile.enable = true requires at least one container in nod.deviceProfile.containers";
        }
        {
          assertion = config.virtualisation.oci-containers.backend == "podman";
          message = "nod.deviceProfile requires virtualisation.oci-containers.backend = \"podman\" (Docker is not supported in this slice)";
        }
      ]
      ++ environmentAssertions
      ++ containerAssertions;

      virtualisation.oci-containers = {
        backend = lib.mkDefault "podman";
        containers = lib.mapAttrs mkContainer cfg.containers;
      };

      systemd.services = lib.mapAttrs' (
        name: container: lib.nameValuePair "podman-${name}" (mkRestart container)
      ) cfg.containers;

      systemd.tmpfiles.rules = [
        "d ${cfg.stateDir} 0755 root root -"
      ]
      ++ lib.concatLists (lib.mapAttrsToList tmpfilesForContainer cfg.containers);

      nod.healthChecks.settleSecs = lib.mkDefault maxStartupSecs;
      nod.healthChecks.systemd.requiredUnits = lib.mkAfter podmanUnits;
      nod.healthChecks.httpProbes = lib.mkAfter healthHttpProbes;
      nod.healthChecks.tcpPorts = lib.mkAfter healthTcpPorts;
      nod.healthChecks.origins = healthOrigins;
    })
  ];
}
