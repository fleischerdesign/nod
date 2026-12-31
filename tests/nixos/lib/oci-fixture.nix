# Deterministic OCI fixture images for vm-device-profile (no IFD).
#
# Each fixture is a one-layer OCI image with no files in the layer: the layer
# is the 1024-byte empty tar blob (sha256 5f70bf18...c6ef). The image config
# differs only by Env NOD_FIXTURE_VERSION, so manifest/config digests are
# computed at evaluation time with builtins.toJSON + builtins.hashString and
# are known without importing from a build. `archive` is a deterministic
# docker-archive tar of the `archive` image for offline archive mode.
{ pkgs }:
let
  lib = pkgs.lib;

  repository = "registry:5000/fixture/app";

  emptyLayerDigest = "sha256:5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef";
  emptyLayerSize = 1024;
  emptyLayer =
    pkgs.runCommand "oci-empty-layer.tar"
      {
        nativeBuildInputs = [ pkgs.coreutils ];
      }
      ''
        truncate -s ${toString emptyLayerSize} $out
      '';

  mkImage =
    { version }:
    let
      config = {
        architecture = "amd64";
        os = "linux";
        created = "1970-01-01T00:00:00Z";
        config = {
          Env = [ "NOD_FIXTURE_VERSION=${version}" ];
          Cmd = [ "/bin/sh" ];
          WorkingDir = "/";
        };
        rootfs = {
          type = "layers";
          diff_ids = [ emptyLayerDigest ];
        };
        history = [
          {
            created = "1970-01-01T00:00:00Z";
            created_by = "nod-device-profile fixture ${version}";
            empty_layer = false;
          }
        ];
      };
      configJson = builtins.toJSON config;
      configDigest = "sha256:${builtins.hashString "sha256" configJson}";
      configHex = lib.removePrefix "sha256:" configDigest;
      manifest = {
        schemaVersion = 2;
        mediaType = "application/vnd.oci.image.manifest.v1+json";
        config = {
          mediaType = "application/vnd.oci.image.config.v1+json";
          size = builtins.stringLength configJson;
          digest = configDigest;
        };
        layers = [
          {
            mediaType = "application/vnd.oci.image.layer.v1.tar";
            size = emptyLayerSize;
            digest = emptyLayerDigest;
          }
        ];
      };
      manifestJson = builtins.toJSON manifest;
      manifestDigest = "sha256:${builtins.hashString "sha256" manifestJson}";
    in
    {
      inherit
        version
        config
        configJson
        configDigest
        configHex
        manifest
        manifestJson
        manifestDigest
        ;
      configFile = pkgs.writeText "oci-config-${version}.json" configJson;
      manifestFile = pkgs.writeText "oci-manifest-${version}.json" manifestJson;
      imageRef = "${repository}@${manifestDigest}";
    };

  mkArchive =
    {
      image,
      tag,
    }:
    let
      dockerManifest = builtins.toJSON [
        {
          Config = "${image.configHex}.json";
          RepoTags = [ "${repository}:${tag}" ];
          Layers = [ "${image.configHex}/layer.tar" ];
        }
      ];
    in
    pkgs.runCommand "oci-archive-${tag}.tar"
      {
        nativeBuildInputs = [
          pkgs.coreutils
          pkgs.gnutar
        ];
      }
      ''
        mkdir -p build/${image.configHex}
        cp ${image.configFile} build/${image.configHex}.json
        cp ${emptyLayer} build/${image.configHex}/layer.tar
        printf '%s' ${lib.escapeShellArg dockerManifest} > build/manifest.json
        tar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
          -cf $out -C build manifest.json ${image.configHex}.json ${image.configHex}/layer.tar
      '';

  v1 = mkImage { version = "v1"; };
  v2 = mkImage { version = "v2"; };
  v1b = mkImage { version = "v1b"; };
  crashLoop = mkImage { version = "crash-loop"; };
  http500 = mkImage { version = "http-500"; };
  v4 = mkImage { version = "v4"; };
  v5 = mkImage { version = "v5"; };
  archiveImage = mkImage { version = "archive"; };
  archive = mkArchive {
    image = archiveImage;
    tag = "archive";
  };
in
{
  inherit
    repository
    emptyLayerDigest
    emptyLayer
    mkImage
    mkArchive
    v1
    v2
    v1b
    crashLoop
    http500
    v4
    v5
    archiveImage
    archive
    ;
}
