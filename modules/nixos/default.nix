# Nod NixOS module: the complete `nod` configuration surface.
#
# This module declares every option that the nod orchestration engine reads
# from a machine's `config.nod` (ADR-004 tier 3). The Rust domain structs under
# `src/domain/config.rs` mirror this surface 1:1 in camelCase / snake_case so a
# value set here round-trips through Nix-evaluated JSON (camelCase) and
# `.nod.toml` (snake_case) unchanged.
#
# The whole `options.nod` tree is what the `NixCliEvaluator` emits as the
# `nod = x.nod` field during host discovery, so the granular build /
# rollout / healthChecks / hooks values deserialize directly onto the
# `HostEntity.nod_config`. Transport is Iroh/node protocol; no SSH profile
# options exist here.

{ lib, config, pkgs, ... }:
let
  cfg = config.nod.daemon;

  # Keeps harmless words readable in ExecStart and quotes anything with
  # spaces or shell metacharacters. `%` and `$` are doubled for systemd's
  # specifier and environment substitution rules.
  escapeArg =
    value:
    let
      text = builtins.replaceStrings [ "%" "$" ] [ "%%" "$$" ] (toString value);
    in
    if text != "" && builtins.match "[A-Za-z0-9_./:@+=,-]+" text != null then
      text
    else
      lib.escapeShellArg text;

  packageBin = if cfg.package == null then "" else "${cfg.package}/bin/nod";
  flakePathArg = if cfg.flakePath == null then "" else escapeArg cfg.flakePath;
  configFileArg = if cfg.configFile == null then null else escapeArg cfg.configFile;
  policyFileArg = if cfg.policyFile == null then null else escapeArg cfg.policyFile;
  eventNotifyArg = if cfg.eventNotify == null then null else escapeArg cfg.eventNotify;

  flags = [
    "--node-config"
    "/etc/nod/node.toml"
    "--socket"
    (escapeArg cfg.socket)
    "--state-dir"
    (escapeArg cfg.stateDir)
  ]
  ++ lib.optional (cfg.flakePath != null) "--flake"
  ++ lib.optionals (cfg.flakePath != null) [ flakePathArg ]
  ++ lib.optionals (configFileArg != null) [ "--config" configFileArg ]
  ++ lib.optionals (policyFileArg != null) [ "--policy" policyFileArg ]
  ++ lib.optionals (eventNotifyArg != null) [ "--event-notify" eventNotifyArg ]
  ++ map escapeArg cfg.extraArgs;


  node = config.nod.node;
  gitopsHasScope = node.gitops != null
    && (node.gitops.all || node.gitops.targets != [ ] || node.gitops.tag != null || node.gitops.role != null);
  appendCapabilities = current: extra: current ++ lib.filter (capability: !(builtins.elem capability current)) extra;
  nodeCapabilitiesEnabled =
    let
      withGitops = appendCapabilities node.capabilities.enabled (
        lib.optional (node.gitops != null) "desired.gitops"
      );
      withBuild = appendCapabilities withGitops (
        lib.optionals (node.build != null) [ "build.execute" "store.serve" "store.pull" ]
      );
    in
    withBuild;
  nodeIdentityConfigured = node.identity.keyPath != null || node.identity.nodeId != null;
  coordinatorEnrollmentEnabled = node.coordinator != null && node.coordinator.enrollment.enabled;
  enrollmentPinConfigured = node.enrollment.coordinatorNodeId != null || node.enrollment.trustAnchor != null;
  enrollmentRemoteConfigured =
    node.enrollment.remote
    && node.enrollment.tokenFile != null
    && enrollmentPinConfigured
    && node.enrollment.coordinatorAddresses != [ ]
    && nodeIdentityConfigured
    && node.transport.iroh.enabled
    && node.trust.tenant != null && node.trust.tenant != ""
    && node.trust.trustDomain != null && node.trust.trustDomain != "";
  storePullCapabilityEnabled = builtins.elem "store.pull" nodeCapabilitiesEnabled;
  builderRoleEnabled = node.build != null || builtins.elem "build.execute" nodeCapabilitiesEnabled;
  authorityCustomerHeld = node.authority != null && node.authority.kind == "customer_held";
  localRollbackEffective =
    if node.gitops == null then
      false
    else if node.gitops.pull.localRollback != null then
      node.gitops.pull.localRollback
    else
      config.nod.deviceProfile.enable || authorityCustomerHeld;
  peerNodeIds = lib.mapAttrsToList (_: peer: peer.nodeId) node.peers;
  authorityAnchors =
    node.trust.trustAnchors
    ++ peerNodeIds
    ++ lib.optional (node.enrollment.trustAnchor != null) node.enrollment.trustAnchor
    ++ lib.optional (node.identity.nodeId != null) node.identity.nodeId
    ++ lib.optional (node.coordinator != null && node.coordinator.nodeId != null) node.coordinator.nodeId
    ++ lib.optional (node.coordinator != null && node.coordinator.trustAnchor != null) node.coordinator.trustAnchor;
  authorityKeys = if node.authority != null then node.authority.authorizationKeys else [ ];
  capabilityIdType = lib.types.strMatching "^[a-z0-9][a-z0-9_-]*(\\.[a-z0-9][a-z0-9_-]*)+$";
  nodeIdType = lib.types.strMatching "^[0-9a-f]{64}$";

  stripNulls =
    value:
    if builtins.isAttrs value then
      lib.mapAttrs (_: item: stripNulls item) (lib.filterAttrs (_: item: item != null) value)
    else if builtins.isList value then
      map stripNulls value
    else
      value;

  nodeConfigAttrs = {
    inherit (node) labels tags roles;
    peers = lib.mapAttrs (_: peer: {
      node_id = peer.nodeId;
      endpoint = peer.endpoint;
      expected_capabilities = peer.expectedCapabilities;
      namespaces = peer.namespaces;
      store_serve = peer.storeServe;
      max_concurrent_requests = peer.maxConcurrentRequests;
      max_bytes_per_sec = peer.maxBytesPerSec;
    }) node.peers;
    identity = {
      key_path = node.identity.keyPath;
      node_id = node.identity.nodeId;
    };
    enrollment = {
      token_file = node.enrollment.tokenFile;
      coordinator_node_id = node.enrollment.coordinatorNodeId;
      coordinator_addresses = node.enrollment.coordinatorAddresses;
      trust_anchor = node.enrollment.trustAnchor;
      remote = node.enrollment.remote;
      display_label = node.enrollment.displayLabel;
      retry_interval_secs = node.enrollment.retryIntervalSecs;
      max_backoff_secs = node.enrollment.maxBackoffSecs;
    };
    trust = {
      tenant = node.trust.tenant;
      trust_domain = node.trust.trustDomain;
      trust_anchors = node.trust.trustAnchors;
      revocation_file = node.trust.revocationFile;
    };
    capabilities = {
      enabled = nodeCapabilitiesEnabled;
    };
    transport = {
      iroh = {
        enabled = node.transport.iroh.enabled;
        relay_mode = node.transport.iroh.relayMode;
        relay_urls = node.transport.iroh.relayUrls;
        relay_tls_roots = node.transport.iroh.relayTlsRoots;
        discovery = {
          enabled = node.transport.iroh.discovery.enabled;
          urls = node.transport.iroh.discovery.urls;
        };
        bind_addr = node.transport.iroh.bindAddr;
        ipv4 = node.transport.iroh.ipv4;
        ipv6 = node.transport.iroh.ipv6;
        port = node.transport.iroh.port;
        standalone_port_range = node.transport.iroh.standalonePortRange;
        max_connections = node.transport.iroh.maxConnections;
        max_streams = node.transport.iroh.maxStreams;
        idle_timeout_secs = node.transport.iroh.idleTimeoutSecs;
        keepalive_interval_secs = node.transport.iroh.keepaliveIntervalSecs;
        alpn = node.transport.iroh.alpn;
      };
    } // lib.optionalAttrs (node.transport.tlsFallback != null) {
      tls_fallback = {
        enabled = node.transport.tlsFallback.enabled;
        endpoint = node.transport.tlsFallback.endpoint;
        server_name = node.transport.tlsFallback.serverName;
        trust_anchor = node.transport.tlsFallback.trustAnchor;
        timeout_secs = node.transport.tlsFallback.timeoutSecs;
      };
    };
    state = {
      root = node.state.root;
      private_dir = node.state.privateDir;
      shared_dir = node.state.sharedDir;
    };
    artifacts = {
      enabled = node.artifacts.enabled;
      cache_dir = node.artifacts.cacheDir;
      max_blob_bytes = node.artifacts.maxBlobBytes;
      max_chunk_bytes = node.artifacts.maxChunkBytes;
      max_chunks = node.artifacts.maxChunks;
      max_parallel_pulls = node.artifacts.maxParallelPulls;
      max_manifest_bytes = node.artifacts.maxManifestBytes;
      require_manifest_signature = node.artifacts.requireManifestSignature;
      trusted_nodes = node.artifacts.trustedNodes;
      http_cache =
        if node.artifacts.httpCache == null
        then null
        else {
          base_url = node.artifacts.httpCache.baseUrl;
          timeout_secs = node.artifacts.httpCache.timeoutSecs;
        };
    };
    cache = {
      enabled = node.cache.enabled;
      namespace = node.cache.namespace;
      cache_dir = node.cache.cacheDir;
      chunk_pool = node.cache.chunkPool;
      compression = node.cache.compression;
      compression_level = node.cache.compressionLevel;
      default_compression = node.cache.defaultCompression;
      upload_txn_ttl_secs = node.cache.uploadTxnTtlSecs;
      gc_grace_secs = node.cache.gcGraceSecs;
      stage = {
        max_bytes = node.cache.stage.maxBytes;
        max_disk_percent = node.cache.stage.maxDiskPercent;
        ttl_secs = node.cache.stage.ttlSecs;
        max_concurrent_transfers = node.cache.stage.maxConcurrentTransfers;
        cleanup_interval_secs = node.cache.stage.cleanupIntervalSecs;
      };
      fetch = {
        max_parallel_chunks = node.cache.fetch.maxParallelChunks;
        max_parallel_sources = node.cache.fetch.maxParallelSources;
        availability_ttl_secs = node.cache.fetch.availabilityTtlSecs;
        availability_max_entries = node.cache.fetch.availabilityMaxEntries;
        request_timeout_secs = node.cache.fetch.requestTimeoutSecs;
        quarantine_secs = node.cache.fetch.quarantineSecs;
      };
      peer = {
        enabled = node.cache.peer.enabled;
        max_bytes = node.cache.peer.maxBytes;
        max_disk_percent = node.cache.peer.maxDiskPercent;
        namespaces = node.cache.peer.namespaces;
        allow_store_paths = node.cache.peer.allowStorePaths;
        ttl_secs = node.cache.peer.ttlSecs;
        max_concurrent_requests = node.cache.peer.maxConcurrentRequests;
        max_requests_per_sec = node.cache.peer.maxRequestsPerSec;
        max_bytes_per_sec = node.cache.peer.maxBytesPerSec;
        max_manifests = node.cache.peer.maxManifests;
        eviction_policy = node.cache.peer.evictionPolicy;
      };
      seeding = {
        wave_preference = node.cache.seeding.wavePreference;
        rollout_wave = node.cache.seeding.rolloutWave;
        rollback = node.cache.seeding.rollback;
        max_chunks_per_peer = node.cache.seeding.maxChunksPerPeer;
        max_parallel_chunks_per_peer = node.cache.seeding.maxParallelChunksPerPeer;
        publish_availability = node.cache.seeding.publishAvailability;
      };
      prefetch = {
        enabled = node.cache.prefetch.enabled;
        namespaces = node.cache.prefetch.namespaces;
        allow_store = node.cache.prefetch.allowStore;
        allow_tier1b = node.cache.prefetch.allowTier1b;
        max_paths = node.cache.prefetch.maxPaths;
      };
      signing = {
        primary_key = node.cache.signing.primaryKey;
        overlap_keys = node.cache.signing.overlapKeys;
      };
      build_through = {
        enabled = node.cache.buildThrough.enabled;
        namespaces = node.cache.buildThrough.namespaces;
        builders = map (builder: {
          node_id = builder.nodeId;
          endpoint = builder.endpoint;
          capabilities = builder.capabilities;
          namespaces = builder.namespaces;
          max_concurrent_builds = builder.maxConcurrentBuilds;
          max_requests_per_sec = builder.maxRequestsPerSec;
          timeout_secs = builder.timeoutSecs;
        }) node.cache.buildThrough.builders;
        max_concurrent_builds = node.cache.buildThrough.maxConcurrentBuilds;
        max_requests_per_sec = node.cache.buildThrough.maxRequestsPerSec;
        timeout_secs = node.cache.buildThrough.timeoutSecs;
        negative_cache_ttl_secs = node.cache.buildThrough.negativeCacheTtlSecs;
        negative_cache_max_entries = node.cache.buildThrough.negativeCacheMaxEntries;
        recursion_budget = node.cache.buildThrough.recursionBudget;
        allowed_derivers = node.cache.buildThrough.allowedDerivers;
        allowed_store_paths = node.cache.buildThrough.allowedStorePaths;
        min_free_bytes = node.cache.buildThrough.minFreeBytes;
        sign_outputs = node.cache.buildThrough.signOutputs;
      };
      signing_key_paths = node.cache.signingKeyPaths;
      storage = {
        backend = node.cache.storage.backend;
        s3 = {
          endpoint = node.cache.storage.s3.endpoint;
          bucket = node.cache.storage.s3.bucket;
          prefix = node.cache.storage.s3.prefix;
          region = node.cache.storage.s3.region;
          path_style = node.cache.storage.s3.pathStyle;
          access_key_id_file = node.cache.storage.s3.accessKeyIdFile;
          secret_access_key_file = node.cache.storage.s3.secretAccessKeyFile;
          access_key_id_env = node.cache.storage.s3.accessKeyIdEnv;
          secret_access_key_env = node.cache.storage.s3.secretAccessKeyEnv;
          timeout_secs = node.cache.storage.s3.timeoutSecs;
          connect_timeout_secs = node.cache.storage.s3.connectTimeoutSecs;
          max_retries = node.cache.storage.s3.maxRetries;
          retry_backoff_ms = node.cache.storage.s3.retryBackoffMs;
          multipart_threshold_bytes = node.cache.storage.s3.multipartThresholdBytes;
          multipart_part_size_bytes = node.cache.storage.s3.multipartPartSizeBytes;
          read_your_writes = node.cache.storage.s3.readYourWrites;
        };
      };
      scrub = {
        enabled = node.cache.scrub.enabled;
        interval_secs = node.cache.scrub.intervalSecs;
        verify_variants = node.cache.scrub.verifyVariants;
        auto_repair = node.cache.scrub.autoRepair;
      };
      upstream_http_caches = map (entry: {
        base_url = entry.baseUrl;
        timeout_secs = entry.timeoutSecs;
      }) node.cache.upstreamHttpCaches;
      chunking = {
        min = node.cache.chunking.min;
        avg = node.cache.chunking.avg;
        max = node.cache.chunking.max;
      };
      quota = {
        max_bytes = node.cache.quota.maxBytes;
        max_manifests = node.cache.quota.maxManifests;
        max_chunks = node.cache.quota.maxChunks;
        max_pins = node.cache.quota.maxPins;
      };
      limits = {
        max_nar_bytes = node.cache.limits.maxNarBytes;
        max_chunk_bytes = node.cache.limits.maxChunkBytes;
        max_chunks = node.cache.limits.maxChunks;
        max_manifest_bytes = node.cache.limits.maxManifestBytes;
        max_narinfo_bytes = node.cache.limits.maxNarinfoBytes;
        max_closure_paths = node.cache.limits.maxClosurePaths;
      };
      trust = {
        trusted_nix_keys = node.cache.trust.trustedNixKeys;
        trusted_builders = node.cache.trust.trustedBuilders;
        require_manifest_signature = node.cache.trust.requireManifestSignature;
        require_nix_signatures = node.cache.trust.requireNixSignatures;
        allow_unsigned = node.cache.trust.allowUnsigned;
        conflict_policy = node.cache.trust.conflictPolicy;
        proof_of_possession = node.cache.trust.proofOfPossession;
        require_closure_complete = node.cache.trust.requireClosureComplete;
      };
      http = {
        enabled = node.cache.http.enabled;
        listen = node.cache.http.listen;
        read_policy = node.cache.http.readPolicy;
        auth_file = node.cache.http.authFile;
        allow_agent_tokens = node.cache.http.allowAgentTokens;
        max_body_bytes = node.cache.http.maxBodyBytes;
        rate_limit_per_sec = node.cache.http.rateLimitPerSec;
        max_concurrent_requests = node.cache.http.maxConcurrentRequests;
        staging_ttl_secs = node.cache.http.stagingTtlSecs;
        priority = node.cache.http.priority;
      };
    };
    store = {
      nix_store_root = node.store.nixStoreRoot;
      state_dir = node.store.stateDir;
      serve = {
        enabled = node.store.serve.enabled;
        serve_paths = node.store.serve.servePaths;
        max_concurrent_exports = node.store.serve.maxConcurrentExports;
        max_requests_per_sec = node.store.serve.maxRequestsPerSec;
        max_bandwidth_bytes_per_sec = node.store.serve.maxBandwidthBytesPerSec;
        manifest_cache_entries = node.store.serve.manifestCacheEntries;
        temp_dir = node.store.serve.tempDir;
      };
      trust = {
        trusted_nodes = node.store.trust.trustedNodes;
        trusted_nix_keys = node.store.trust.trustedNixKeys;
        revoked_nix_keys = node.store.trust.revokedNixKeys;
        require_manifest_signature = node.store.trust.requireManifestSignature;
        require_nix_signatures = node.store.trust.requireNixSignatures;
        content_addressed_exempt = node.store.trust.contentAddressedExempt;
      };
      limits = {
        max_chunk_bytes = node.store.limits.maxChunkBytes;
        max_chunks = node.store.limits.maxChunks;
        max_manifest_bytes = node.store.limits.maxManifestBytes;
        max_nar_bytes = node.store.limits.maxNarBytes;
        max_closure_paths = node.store.limits.maxClosurePaths;
        max_references_per_path = node.store.limits.maxReferencesPerPath;
        max_closure_page_entries = node.store.limits.maxClosurePageEntries;
        max_chunk_request_entries = node.store.limits.maxChunkRequestEntries;
        max_closure_spool_bytes = node.store.limits.maxClosureSpoolBytes;
        max_plan_metadata_bytes = node.store.limits.maxPlanMetadataBytes;
      };
      transfer = {
        max_parallel_paths = node.store.transfer.maxParallelPaths;
        max_parallel_chunks = node.store.transfer.maxParallelChunks;
        max_sources = node.store.transfer.maxSources;
        request_timeout_secs = node.store.transfer.requestTimeoutSecs;
        path_timeout_secs = node.store.transfer.pathTimeoutSecs;
        quarantine_secs = node.store.transfer.quarantineSecs;
        retry_attempts = node.store.transfer.retryAttempts;
      };
      staging = {
        max_bytes = node.store.staging.maxBytes;
        max_disk_percent = node.store.staging.maxDiskPercent;
        min_free_bytes = node.store.staging.minFreeBytes;
        ttl_secs = node.store.staging.ttlSecs;
        max_concurrent_transfers = node.store.staging.maxConcurrentTransfers;
        cleanup_interval_secs = node.store.staging.cleanupIntervalSecs;
      };
      cleanup = {
        temp_ttl_secs = node.store.cleanup.tempTtlSecs;
        stale_lease_ttl_secs = node.store.cleanup.staleLeaseTtlSecs;
        published_root_ttl_secs = node.store.cleanup.publishedRootTtlSecs;
      };
    };
    audit = {
      forward = {
        peer = node.audit.forward.peer;
        interval_secs = node.audit.forward.intervalSecs;
        max_records = node.audit.forward.maxRecords;
        retry_backoff_secs = node.audit.forward.retryBackoffSecs;
        max_backoff_secs = node.audit.forward.maxBackoffSecs;
      };
    };
    policy = {
      trust_anchors = node.policy.trustAnchors;
    };
    integrations = {
      reconcile = node.integrations.reconcile;
      max_parallel = node.integrations.maxParallel;
    };
    providers = {
      config_dir = node.providers.configDir;
      enabled = map (provider: {
        name = provider.name;
        command = provider.command;
        settings_file = provider.settingsFile;
        capabilities = provider.capabilities;
      }) node.providers.enabled;
    };
    exec = {
      command = {
        enabled = node.exec.command.enabled;
        timeout_secs = node.exec.command.timeoutSecs;
      };
    };
  } // lib.optionalAttrs (node.build != null) {
    build = {
      adapters = node.build.adapters;
      slots = node.build.slots;
      lease_ttl_secs = node.build.leaseTtlSecs;
      lease_renew_interval_secs = node.build.leaseRenewIntervalSecs;
      max_parallel = node.build.maxParallel;
      max_retries = node.build.maxRetries;
      step_timeout_secs = node.build.stepTimeoutSecs;
      min_free_bytes = node.build.minFreeBytes;
      campaign_retention_secs = node.build.campaignRetentionSecs;
      pull_mode = node.build.pullMode;
      default_verification = node.build.defaultVerification;
      batching = {
        enabled = node.build.batching.enabled;
        max_steps_per_batch = node.build.batching.maxStepsPerBatch;
        max_total_slots = node.build.batching.maxTotalSlots;
      };
      coordinator_quotas = node.build.coordinatorQuotas;
      platforms = node.build.platforms;
      features = node.build.features;
      adapter_settings = node.build.adapterSettings;
    };
  } // lib.optionalAttrs (node.gitops != null) {
    gitops = {
      remote = node.gitops.remote;
      branch = node.gitops.branch;
      flake_path = node.gitops.flakePath;
      interval_secs = node.gitops.intervalSecs;
      gate_interval_secs = node.gitops.gateIntervalSecs;
      offline_backoff_secs = node.gitops.offlineBackoffSecs;
      offline_backoff_max_secs = node.gitops.offlineBackoffMaxSecs;
      gone_after_secs = node.gitops.goneAfterSecs;
      jitter_percent = node.gitops.jitterPercent;
      targets = node.gitops.targets;
      all = node.gitops.all;
      tag = node.gitops.tag;
      role = node.gitops.role;
      strategy = node.gitops.strategy;
      batch_size = node.gitops.batchSize;
      concurrency = node.gitops.concurrency;
      fail_fast = node.gitops.failFast;
      auto_rollback = node.gitops.autoRollback;
      canary_hold_secs = node.gitops.canaryHoldSecs;
      require_canary_healthy = node.gitops.requireCanaryHealthy;
      allow_downgrade = node.gitops.allowDowngrade;
      require_signature = node.gitops.requireSignature;
      last_hosts = node.gitops.lastHosts;
      release_authorizations_dir = node.gitops.releaseAuthorizationsDir;
      build = {
        pool = node.gitops.build.pool;
        allow_self_build = node.gitops.build.allowSelfBuild;
        allow_local_fallback = node.gitops.build.allowLocalFallback;
        max_parallel = node.gitops.build.maxParallel;
        distributed = node.gitops.build.distributed;
        verification = node.gitops.build.verification;
      };
      pull = {
        enabled = node.gitops.pull.enabled;
        actions = node.gitops.pull.actions;
        local_rollback =
          if node.gitops.pull.localRollback != null then
            node.gitops.pull.localRollback
          else if config.nod.deviceProfile.enable then
            true
          else
            null;
      };
    };
  } // lib.optionalAttrs (node.coordinator != null) {
    coordinator = {
      enabled = node.coordinator.enabled;
      node_id = node.coordinator.nodeId;
      addresses = node.coordinator.addresses;
      trust_anchor = node.coordinator.trustAnchor;
      enrollment = {
        enabled = node.coordinator.enrollment.enabled;
        pending_ttl_secs = node.coordinator.enrollment.pendingTtlSecs;
        max_pending_devices = node.coordinator.enrollment.maxPendingDevices;
        max_tokens = node.coordinator.enrollment.maxTokens;
        rate_limit_per_minute = node.coordinator.enrollment.rateLimitPerMinute;
      };
    };
  } // lib.optionalAttrs (node.authority != null) {
    authority = {
      kind = node.authority.kind;
      coordinator_node_id = node.authority.coordinatorNodeId;
      tenant = node.authority.tenant;
    } // lib.optionalAttrs (node.authority.kind == "customer_held") {
      authorization_keys = node.authority.authorizationKeys;
      max_validity_days = node.authority.maxValidityDays;
    };
  } // lib.optionalAttrs (node.lease != null) {
    lease = {
      ttl_secs = node.lease.ttlSecs;
      renew_interval_secs = node.lease.renewIntervalSecs;
    };
  };

  nodeConfigFile = (pkgs.formats.toml { }).generate "nod-node.toml" (stripNulls nodeConfigAttrs);

  # Device-local health contract read by a target daemon (ADR-098). Written
  # only for pull-enabled hosts; the origins map stays out of healthChecks and
  # is carried at top level.
  healthContractFile = pkgs.writeText "nod-health.json" (
    builtins.toJSON {
      schema = "nod-health/v1";
      healthChecks = lib.filterAttrs (name: _: name != "origins") config.nod.healthChecks;
      origins = config.nod.healthChecks.origins;
    }
  );

  # systemd's StateDirectory entries are relative to /var/lib.
  stateDirectory =
    if lib.hasPrefix "/var/lib/" cfg.stateDir then
      lib.removePrefix "/var/lib/" cfg.stateDir
    else
      null;
in
{
  imports = [
    ./boot-assessment.nix
    ./device-image.nix
    ./device-profile.nix
  ];

  options.nod = {

    enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether the Nod agent is enabled for this machine. When disabled, the
        host is treated as a plain flake target with no orchestration profile.
      '';
    };

    peerEndpoint = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = config.networking.hostName;
      description = ''
        Node endpoint/ticket or address nod uses to reach this machine. Falls
        back to `networking.hostName` when unset.
      '';
    };

    nodeId = lib.mkOption {
      type = lib.types.nullOr nodeIdType;
      default = null;
      description = ''
        Pinned node identity (64 lowercase hex Ed25519 key) advertised in host
        discovery. Identity material itself is managed by `nod.node.identity`.
      '';
    };

    expectedCapabilities = lib.mkOption {
      type = lib.types.listOf capabilityIdType;
      default = [ ];
      description = ''
        Capabilities the fleet expects this host to advertise.
      '';
    };

    roles = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = ''
        Open role labels for this host (trimmed, non-empty, bounded, no control
        characters). Roles are selection/display metadata only and never grant
        capabilities or authorization; capabilities are the single ability
        model.
      '';
    };

    tags = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [];
      description = ''
        Operator-assignable tags used for fleet filtering (`--tag`).
      '';
    };

    availability = lib.mkOption {
      type = lib.types.enum [ "always-on" "intermittent" ];
      default = "always-on";
      description = ''
        Fleet verification availability for this host (ADR-090). `always-on`
        (default; servers) means `last_verified_rev` advances only while the
        host is reachable with a fresh Healthy verdict: offline (regardless of
        `goneAfterSecs`), missing memory, misconfigured or stale/unhealthy
        blocks. `intermittent` (laptops/desktops) excuses absence — offline or
        missing memory is pending and non-blocking — but never excuses an
        observed defect: misconfigured blocks, and a reachable host must have
        a fresh Healthy verdict. This is explicit host profile data, not a
        role or tag.
      '';
    };

    dependsOn = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [];
      description = ''
        List of host names that must be successfully deployed before this host.
      '';
    };

    description = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Optional human-readable description of the host.
      '';
    };

    build = lib.mkOption {
      type = lib.types.submodule {
        options = {
          buildHost = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Machine that builds this host's toplevel closure, for every
              deployment path (`nod build`, `switch`/`test`/`boot`, `sync`,
              the daemon). Null uses the target's own `exec.build` when
              advertised, otherwise a local build. The builder must be a
              discovered fleet host advertising `exec.build`. A `.nod.toml`
              `[hosts.<name>.build].build_host` overrides this flake default;
              `nod build --builder` overrides both for that invocation.
            '';
          };
          substituters = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Extra substituter URIs used during evaluation.
            '';
          };
          trustedPublicKeys = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Public keys trusted for closure signing.
            '';
          };
          evalFlags = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Extra `nix eval` flags applied when evaluating this host.
            '';
          };
          showTrace = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Emit evaluation trace output for this host.
            '';
          };
          impure = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Allow the use of non-pure values during evaluation.
            '';
          };
        };
      };
      default = {
        substituters = [];
        trustedPublicKeys = [];
        evalFlags = [];
        showTrace = false;
        impure = false;
      };
      description = ''
        Build customisation options (1:1 with `options.nod.build`).
      '';
    };

    rollout = lib.mkOption {
      type = lib.types.submodule {
        options = {
          priority = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 100;
            description = ''
              Lower numbers take precedence during a fleet rollout.
            '';
          };
          action = lib.mkOption {
            type = lib.types.enum [
              "switch"
              "boot"
              "test"
              "dry-run"
            ];
            default = "switch";
            description = ''
              The activation action performed by the switch command.
            '';
          };
          autoRollback = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Automatically roll back on a failed activation.
            '';
          };
          reboot = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Reboot the host after activation.
            '';
          };
          magicRollback = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Use the magic quiescence-based rollback scheme.
            '';
          };
          magicRollbackTimeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 60;
            description = ''
              How long the magic rollback waits for quiescence.
            '';
          };
          dependsOn = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              List of host names that must be successfully deployed before this host.
            '';
          };
        };
      };
      default = {
        priority = 100;
        action = "switch";
        autoRollback = true;
        reboot = false;
        magicRollback = true;
        magicRollbackTimeoutSecs = 60;
        dependsOn = [];
      };
      description = ''
        Rollout / activation options (1:1 with `options.nod.rollout`).
      '';
    };

    healthChecks = lib.mkOption {
      type = lib.types.submodule {
        options = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Whether health checks run after activation.
            '';
          };
          timeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 30;
            description = ''
              Global health-check timeout in seconds.
            '';
          };
          settleSecs = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 0;
            description = ''
              Settle window in seconds after activation; 0 keeps the immediate
              post-switch verdict. During the window the target samples every
              2 seconds and fails early on a failed required unit or a restart
              counter increase (ADR-098).
            '';
          };
          origins = lib.mkOption {
            type = lib.types.attrsOf lib.types.str;
            default = { };
            description = ''
              Internal problem-label to setting-name map used to render
              readable health findings (ADR-098). Filled by profile modules
              and written into `/etc/nod/health.json`; not for `.nod.toml`.
            '';
          };
          systemd = lib.mkOption {
            type = lib.types.submodule {
              options = {
                checkRunning = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Verify that required systemd units are running.
                  '';
                };
                checkFailedUnits = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Report any systemd units in a failed state.
                  '';
                };
                checkRestartLoops = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Report units that systemd is restarting on its own
                    (`activating`/`auto-restart`).
                  '';
                };
                checkChangedUnits = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Verify the units this activation restarted, started,
                    reloaded or added.
                  '';
                };
                maxRestarts = lib.mkOption {
                  type = lib.types.ints.unsigned;
                  default = 0;
                  description = ''
                    Allowed increase of `NRestarts` per declared unit relative
                    to the pre-activation baseline.
                  '';
                };
                requiredUnits = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [];
                  description = ''
                    systemd units that must be active after activation.
                  '';
                };
              };
            };
            default = {
              checkRunning = true;
              checkFailedUnits = true;
              checkRestartLoops = true;
              checkChangedUnits = true;
              requiredUnits = [];
              maxRestarts = 0;
            };
            description = ''
              systemd unit verification sub-settings.
            '';
          };
          tcpPorts = lib.mkOption {
            type = lib.types.listOf lib.types.port;
            default = [];
            description = ''
              TCP ports that must be listening after activation.
            '';
          };
          httpProbes = lib.mkOption {
            type = lib.types.listOf (
              lib.types.submodule {
                options = {
                  url = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      URL to probe over HTTP(S).
                    '';
                  };
                  expectedStatus = lib.mkOption {
                    type = lib.types.int;
                    default = 200;
                    description = ''
                      The HTTP status code expected from the probe.
                    '';
                  };
                  timeoutSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 10;
                    description = ''
                      Per-probe timeout in seconds.
                    '';
                  };
                };
              }
            );
            default = [];
            description = ''
              HTTP probes that must succeed after activation.
            '';
          };
          customProbes = lib.mkOption {
            type = lib.types.listOf (
              lib.types.submodule {
                options = {
                  name = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Stable name for this custom probe.
                    '';
                  };
                  command = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Shell command that checks the host; a zero exit status
                      indicates a passing probe.
                    '';
                  };
                  timeoutSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 10;
                    description = ''
                      Per-probe timeout in seconds.
                    '';
                  };
                };
              }
            );
            default = [];
            description = ''
              Custom command-based probes that must succeed after activation.
            '';
          };
        };
      };
      default = {
        enable = true;
        timeoutSecs = 30;
        settleSecs = 0;
        origins = { };
        tcpPorts = [];
        httpProbes = [];
        customProbes = [];
      };
      description = ''
        Health-verification options (1:1 with `options.nod.healthChecks`).
      '';
    };

    hooks = lib.mkOption {
      type = lib.types.submodule {
        options = {
          preSwitchHook = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command run immediately before activation.
            '';
          };
          postSwitchHook = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command run immediately after activation.
            '';
          };
        };
      };
      default = {
        preSwitchHook = null;
        postSwitchHook = null;
      };
      description = ''
        Switch lifecycle hooks (1:1 with `options.nod.hooks`).
      '';
    };

    daemon = lib.mkOption {
      type = lib.types.submodule {
        options = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the nod node runtime service on this host and include it
              in daemon inventory queries.
            '';
          };
          socket = lib.mkOption {
            type = lib.types.str;
            default = "/run/nod/daemon.sock";
            description = ''
              Socket the daemon binds; also the endpoint clients use.
            '';
          };
          package = lib.mkOption {
            type = lib.types.nullOr lib.types.package;
            default = null;
            description = ''
              The `nod` package providing the binary. Required when `enable`
              is true.
            '';
          };
          flakePath = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Optional flake root / WorkingDirectory default used by the
              provider reconciliation loop and GitOps worker when not set in
              `node.gitops.flakePath`. Runtime-only nodes need no flake path.
            '';
          };
          configFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Provider declaration configuration file passed as `--config`.
            '';
          };
          policyFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Governance policy file passed as `--policy` and installed as the
              mandatory system policy `/etc/nod/policy.toml` (mode 0644) when
              it is not already that path.
            '';
          };
          eventNotify = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command invoked asynchronously with each event record JSON line
              on stdin; passed as `--event-notify`.
            '';
          };
          stateDir = lib.mkOption {
            type = lib.types.str;
            default = "/var/lib/nod";
            description = ''
              Directory holding runtime state and locks; passed as
              `--state-dir`.
            '';
          };
          environmentFiles = lib.mkOption {
            type = lib.types.listOf (lib.types.either lib.types.path lib.types.str);
            default = [ ];
            description = ''
              Environment files passed to systemd as `EnvironmentFile=`.
            '';
          };
          user = lib.mkOption {
            type = lib.types.str;
            default = "nod";
            description = ''
              Systemd service user. When set to the default `nod`, the module
              creates a system user `nod` (no login shell, home = stateDir,
              createHome = false); overriding it to another name makes that
              account operator-managed.
            '';
          };
          group = lib.mkOption {
            type = lib.types.str;
            default = "nod";
            description = ''
              Systemd service group. When set to the default `nod`, the module
              creates a system group `nod`; overriding it to another name makes
              that group operator-managed.
            '';
          };
          timeoutStopSec = lib.mkOption {
            type = lib.types.ints.positive;
            default = 900;
            description = ''
              Time systemd waits for the daemon to stop.
            '';
          };
          extraArgs = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Additional arguments appended to `ExecStart`.
            '';
          };
        };
      };
      default = { };
      description = ''
        Node runtime daemon service and process options. GitOps worker
        configuration lives under `options.nod.node.gitops`; integration loop
        reconciliation under `options.nod.node.integrations.reconcile`.
        Endpoint metadata (`enable`, `socket`) is also emitted in
        `config.nod.daemon` for fleet inventory queries.
      '';
    };


    node = lib.mkOption {
      type = lib.types.submodule {
        options = {
          labels = lib.mkOption {
            type = lib.types.attrsOf lib.types.str;
            default = { };
            description = ''
              Node labels advertised in the node descriptor.
            '';
          };
          tags = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Operator tags advertised in the node descriptor.
            '';
          };
          roles = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Open role labels advertised in the node descriptor. Roles are
              selection/display metadata only and never grant capabilities.
            '';
          };
          peers = lib.mkOption {
            type = lib.types.attrsOf (
              lib.types.submodule {
                options = {
                  nodeId = lib.mkOption {
                    type = nodeIdType;
                    description = ''
                      Peer node identity (64 lowercase hex Ed25519 public key).
                    '';
                  };
                  endpoint = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Explicit Iroh endpoint ticket or node address.
                    '';
                  };
                  expectedCapabilities = lib.mkOption {
                    type = lib.types.listOf capabilityIdType;
                    default = [ ];
                    description = ''
                      Capabilities expected from this peer.
                    '';
                  };
                  namespaces = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ ];
                    description = ''
                      Explicit cache namespace grants exchanged with this peer
                      (empty = default deny; cache-only, separate from core
                      `[store.serve]`).
                    '';
                  };
                  storeServe = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Explicit server authorization for this authenticated peer
                      to request core store-path serving (default deny).
                    '';
                  };
                  maxConcurrentRequests = lib.mkOption {
                    type = lib.types.nullOr (lib.types.ints.between 1 256);
                    default = null;
                    description = ''
                      Optional per-peer concurrent cache request cap.
                    '';
                  };
                  maxBytesPerSec = lib.mkOption {
                    type = lib.types.nullOr lib.types.ints.positive;
                    default = null;
                    description = ''
                      Optional per-peer cache bandwidth cap in bytes/second.
                    '';
                  };
                };
              }
            );
            default = { };
            description = ''
              Explicit node peers (node id, endpoint/ticket and expected
              capabilities).
            '';
          };
          identity = lib.mkOption {
            type = lib.types.submodule {
              options = {
                keyPath = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Path to the node Ed25519 key in private state (never stored
                    in the world-readable config).
                  '';
                };
                nodeId = lib.mkOption {
                  type = lib.types.nullOr nodeIdType;
                  default = null;
                  description = ''
                    Pinned/advertised node id (64 lowercase hex Ed25519 public
                    key).
                  '';
                };
              };
            };
            default = { };
            description = ''
              Node identity key path and pinned node id.
            '';
          };
          enrollment = lib.mkOption {
            type = lib.types.submodule {
              options = {
                tokenFile = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    File containing a one-time enrollment token. Tokens are
                    never stored inline in the Nix store.
                  '';
                };
                coordinatorNodeId = lib.mkOption {
                  type = lib.types.nullOr nodeIdType;
                  default = null;
                  description = ''
                    Coordinator NodeId to enroll with (64 lowercase hex).
                  '';
                };
                coordinatorAddresses = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = ''
                    Coordinator addresses/tickets.
                  '';
                };
                trustAnchor = lib.mkOption {
                  type = lib.types.nullOr nodeIdType;
                  default = null;
                  description = ''
                    Pinned coordinator trust anchor (64 lowercase hex).
                  '';
                };
                remote = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = ''
                    Enable remote coordinator enrollment instead of the legacy
                    local token-file path.
                  '';
                };
                displayLabel = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Optional human display label (1..=64 printable characters;
                    defaults to the OS hostname).
                  '';
                };
                retryIntervalSecs = lib.mkOption {
                  type = lib.types.int;
                  default = 5;
                  description = ''
                    Base enrollment retry/poll interval in seconds (1..=300).
                  '';
                };
                maxBackoffSecs = lib.mkOption {
                  type = lib.types.int;
                  default = 300;
                  description = ''
                    Maximum enrollment retry backoff in seconds
                    (>= retryIntervalSecs, <= 3600).
                  '';
                };
              };
            };
            default = { };
            description = ''
              Enrollment token file, coordinator node id/addresses, trust
              anchor and remote enrollment settings.
            '';
          };
          trust = lib.mkOption {
            type = lib.types.submodule {
              options = {
                tenant = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Tenant binding advertised when connected.
                  '';
                };
                trustDomain = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Trust domain advertised when connected.
                  '';
                };
                trustAnchors = lib.mkOption {
                  type = lib.types.listOf nodeIdType;
                  default = [ ];
                  description = ''
                    Trusted Ed25519 public keys/anchors (64 lowercase hex).
                  '';
                };
                revocationFile = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Optional revocation list path.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Tenant/trust-domain binding, trust anchors and revocation list.
            '';
          };
          capabilities = lib.mkOption {
            type = lib.types.submodule {
              options = {
                enabled = lib.mkOption {
                  type = lib.types.listOf capabilityIdType;
                  default = [ ];
                  description = ''
                    Explicitly enabled node capabilities (for example
                    `exec.status`, `exec.build`, `provider.run`). Empty means
                    no capabilities; there are no implicit all-capable defaults.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Enabled node capabilities.
            '';
          };
          transport = lib.mkOption {
            type = lib.types.submodule {
              options = {
                iroh = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = ''
                          Enable the Iroh QUIC endpoint. Iroh opens UDP sockets
                          only; there is no inbound TCP listener. Firewall
                          guidance: allow outbound UDP/QUIC to configured
                          relays and peers, and optionally inbound UDP for
                          direct connections. Direct connections are an
                          optimization; outbound-only networks can use a
                          configured relay. Relay outages degrade to direct
                          paths when reachable or trigger the configured TLS
                          fallback/backoff; public n0 relays are never used
                          unless `relayMode = "default"` is explicitly set.
                        '';
                      };
                      relayMode = lib.mkOption {
                        type = lib.types.enum [
                          "disabled"
                          "direct_only"
                          "configured"
                          "default"
                        ];
                        default = "direct_only";
                        description = ''
                          Relay mode: `disabled`/`direct_only` use no relay;
                          `configured` uses the self-hosted `relayUrls` with
                          failover between them; `default` explicitly opts in
                          to public n0 relays.
                        '';
                      };
                      relayUrls = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = ''
                          HTTPS relay URLs; required when `relayMode =
                          configured`. Multiple URLs are used for failover
                          when the active relay is unavailable.
                        '';
                      };
                      relayTlsRoots = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = ''
                          Additional CA certificate files (PEM or DER) trusted
                          for configured self-hosted relays. Paths must be
                          absolute; requires `relayMode = configured`.
                        '';
                      };
                      discovery = lib.mkOption {
                        type = lib.types.submodule {
                          options = {
                            enabled = lib.mkOption {
                              type = lib.types.bool;
                              default = false;
                              description = ''
                                Enable explicit discovery via `urls` (off by
                                default; no mandatory public discovery).
                              '';
                            };
                            urls = lib.mkOption {
                              type = lib.types.listOf lib.types.str;
                              default = [ ];
                              description = ''
                                Optional discovery service URLs. Endpoints are
                                normally exchanged as explicit NodeAddr/tickets
                                or through configured relays.
                              '';
                            };
                          };
                        };
                        default = { };
                        description = ''
                          Iroh discovery settings (disabled by default).
                        '';
                      };
                      bindAddr = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = ''
                          Bind IP address; unset binds according to `ipv4`/`ipv6`.
                        '';
                      };
                      ipv4 = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = ''
                          Bind IPv4.
                        '';
                      };
                      ipv6 = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = ''
                          Bind IPv6.
                        '';
                      };
                      port = lib.mkOption {
                        type = lib.types.ints.between 0 65535;
                        default = 0;
                        description = ''
                          UDP port; `0` selects an ephemeral port.
                        '';
                      };
                      standalonePortRange = lib.mkOption {
                        type = lib.types.nullOr (
                          lib.types.submodule {
                            options = {
                              start = lib.mkOption {
                                type = lib.types.ints.between 1 65535;
                                description = ''
                                  First inclusive UDP candidate port (at least 1).
                                '';
                              };
                              end = lib.mkOption {
                                type = lib.types.ints.between 1 65535;
                                description = ''
                                  Last inclusive UDP candidate port (at most 65535).
                                '';
                              };
                            };
                          }
                        );
                        default = null;
                        description = ''
                          Optional inclusive UDP port range (at most 16 ports)
                          for short-lived standalone CLI serving endpoints.
                          When set, standalone CLI artifact/store serving
                          binds the first free port in ascending order and
                          propagates the actual endpoint ticket in-band; the
                          daemon always keeps the stable fixed `port`. Unset
                          preserves fixed `port` behavior (`port = 0` stays
                          ephemeral). The range must not include a non-zero
                          `port`.
                        '';
                      };
                      maxConnections = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.positive;
                        default = null;
                        description = ''
                          Maximum concurrent connections.
                        '';
                      };
                      maxStreams = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.positive;
                        default = null;
                        description = ''
                          Maximum concurrent streams per connection.
                        '';
                      };
                      idleTimeoutSecs = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.positive;
                        default = null;
                        description = ''
                          Idle connection timeout in seconds (default 60).
                        '';
                      };
                      keepaliveIntervalSecs = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.positive;
                        default = null;
                        description = ''
                          Keepalive interval in seconds.
                        '';
                      };
                      alpn = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = ''
                          ALPN/protocol identifier (default `nod-node/1`).
                        '';
                      };
                    };
                  };
                  default = { };
                  description = ''
                    `[transport.iroh]` settings (relay, discovery, bind,
                    limits). No inbound TCP listener is opened; firewall
                    guidance: allow outbound UDP/QUIC to relays/peers and
                    optionally inbound UDP for direct connections. Relay
                    outages degrade to direct paths or the optional TLS
                    fallback with typed status/errors and backoff; public n0
                    relays are never selected unless explicitly configured.
                  '';
                };
                tlsFallback = lib.mkOption {
                  type = lib.types.nullOr (
                    lib.types.submodule {
                      options = {
                        enabled = lib.mkOption {
                          type = lib.types.bool;
                          default = false;
                          description = ''
                            Enable the optional outbound mTLS/HTTP2 gateway
                            fallback transport. Off by default; strict
                            Iroh-only deployments leave it disabled and cannot
                            traverse networks that block UDP/QUIC.
                          '';
                        };
                        endpoint = lib.mkOption {
                          type = lib.types.nullOr lib.types.str;
                          default = null;
                          description = ''
                            Outbound mTLS gateway URL (`https://...`); required
                            when enabled. No inbound TCP listener is opened.
                          '';
                        };
                        serverName = lib.mkOption {
                          type = lib.types.nullOr lib.types.str;
                          default = null;
                          description = ''
                            Expected server name/SNI.
                          '';
                        };
                        trustAnchor = lib.mkOption {
                          type = lib.types.nullOr lib.types.str;
                          default = null;
                          description = ''
                            Pinned trust anchor: path to a CA certificate
                            file (PEM or DER) for the gateway. When unset, the
                            compiled-in Mozilla root set is used.
                          '';
                        };
                        timeoutSecs = lib.mkOption {
                          type = lib.types.nullOr lib.types.ints.positive;
                          default = null;
                          description = ''
                            Connect/operation timeout in seconds.
                          '';
                        };
                      };
                    }
                  );
                  default = null;
                  description = ''
                    Optional `[transport.tls_fallback]` outbound mTLS/HTTP2
                    gateway transport (same node protocol; never SSH). Off by
                    default; used where UDP/QUIC is blocked when enabled.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Transport configuration.
            '';
          };
          state = lib.mkOption {
            type = lib.types.submodule {
              options = {
                root = lib.mkOption {
                  type = lib.types.str;
                  default = cfg.stateDir;
                  description = ''
                    Root state directory (must match `nod.daemon.stateDir`).
                  '';
                };
                privateDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Private state directory (defaults to `<root>/private`).
                  '';
                };
                sharedDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Shared state directory (defaults to `<root>/shared`).
                  '';
                };
              };
            };
            default = { };
            description = ''
              State directory layout.
            '';
          };
          artifacts = lib.mkOption {
            type = lib.types.submodule {
              options = {
                enabled = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = ''
                    Enable the generic content-addressed artifact cache and
                    Iroh blobs data plane for opaque content (graphs, blobs).
                    Core store-path transfer and `store.pull`/`store.serve`
                    do not require artifacts.
                  '';
                };
                cacheDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Absolute cache root (defaults to
                    `<state.root>/shared/artifacts`). Stores content-addressed
                    blobs, manifest index, temporary payloads and GC roots.
                  '';
                };
                maxBlobBytes = lib.mkOption {
                  type = lib.types.ints.positive;
                  default = 8589934592;
                  description = ''
                    Maximum artifact payload size in bytes.
                  '';
                };
                maxChunkBytes = lib.mkOption {
                  type = lib.types.ints.between 1 1048576;
                  default = 1048576;
                  description = ''
                    Maximum bytes per artifact chunk (at most 1 MiB).
                  '';
                };
                maxChunks = lib.mkOption {
                  type = lib.types.ints.positive;
                  default = 100000;
                  description = ''
                    Maximum chunks per manifest.
                  '';
                };
                maxParallelPulls = lib.mkOption {
                  type = lib.types.ints.between 1 64;
                  default = 4;
                  description = ''
                    Maximum parallel chunk pulls.
                  '';
                };
                maxManifestBytes = lib.mkOption {
                  type = lib.types.ints.positive;
                  default = 67108864;
                  description = ''
                    Maximum canonical manifest size in bytes.
                  '';
                };
                requireManifestSignature = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Require a valid manifest signature by a trusted serving
                    node before pulling.
                  '';
                };
                trustedNodes = lib.mkOption {
                  type = lib.types.listOf nodeIdType;
                  default = [ ];
                  description = ''
                    Trusted serving node ids allowed to serve artifacts to this
                    node (default-deny when empty).
                  '';
                };
                httpCache = lib.mkOption {
                  type = lib.types.nullOr (
                    lib.types.submodule {
                      options = {
                        baseUrl = lib.mkOption {
                          type = lib.types.str;
                          description = ''
                            Base URL of a read-only HTTP content-addressed
                            cache (`http://` or `https://`).
                          '';
                        };
                        timeoutSecs = lib.mkOption {
                          type = lib.types.nullOr lib.types.ints.positive;
                          default = null;
                          description = ''
                            HTTP request timeout in seconds.
                          '';
                        };
                      };
                    }
                  );
                  default = null;
                  description = ''
                    Optional read-only HTTP cache source; iroh-blobs remains
                    the primary data plane.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Artifact/store transfer, cache, trust and Nix import
              configuration.
            '';
          };
          cache = lib.mkOption {
            type = lib.types.submodule {
              options = {
                enabled = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = ''
                    Enable the namespace-scoped cache engine (chunk store,
                    embedded redb metadata index, manifests, pins/GC, signing
                    and cache capabilities). The HTTP listener remains off
                    unless `cache.http.enabled` is explicitly set.
                  '';
                };
                namespace = lib.mkOption {
                  type = lib.types.strMatching "^[a-z0-9][a-z0-9._-]{0,63}$";
                  default = "default";
                  description = ''
                    Cache namespace (tenant/trust domain) served by default.
                  '';
                };
                cacheDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Absolute cache storage root (defaults to
                    `<state.root>/shared/cache`).
                  '';
                };
                chunkPool = lib.mkOption {
                  type = lib.types.enum [ "isolated" "shared" ];
                  default = "isolated";
                  description = ''
                    Chunk pool isolation mode (`shared` is opt-in for
                    cross-namespace deduplication).
                  '';
                };
                compression = lib.mkOption {
                  type = lib.types.enum [ "zstd" "none" ];
                  default = "zstd";
                  description = "At-rest chunk compression codec.";
                };
                compressionLevel = lib.mkOption {
                  type = lib.types.nullOr (lib.types.ints.between 1 22);
                  default = 3;
                  description = "Zstd compression level (1..=22) or null when uncompressed.";
                };
                defaultCompression = lib.mkOption {
                  type = lib.types.enum [ "zstd" "none" ];
                  default = "zstd";
                  description = "Default HTTP NAR variant compression.";
                };
                uploadTxnTtlSecs = lib.mkOption {
                  type = lib.types.ints.positive;
                  default = 3600;
                  description = "Pending upload transaction TTL in seconds.";
                };
                gcGraceSecs = lib.mkOption {
                  type = lib.types.ints.unsigned;
                  default = 86400;
                  description = "GC grace period in seconds.";
                };
                stage = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 268435456;
                        description = "Hard Tier 1 staging byte quota.";
                      };
                      maxDiskPercent = lib.mkOption {
                        type = lib.types.nullOr (lib.types.ints.between 1 90);
                        default = null;
                        description = "Optional Tier 1 staging filesystem percentage cap.";
                      };
                      ttlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 3600;
                        description = "Tier 1 staging entry TTL in seconds.";
                      };
                      maxConcurrentTransfers = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 4;
                        description = "Maximum concurrent staging transfers.";
                      };
                      cleanupIntervalSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 30;
                        description = "Periodic staging cleanup interval in seconds.";
                      };
                    };
                  };
                  default = { };
                  description = "Bounded Tier 1 ephemeral staging configuration.";
                };
                fetch = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxParallelChunks = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 8;
                        description = "Maximum concurrent chunk streams per source.";
                      };
                      maxParallelSources = lib.mkOption {
                        type = lib.types.ints.between 1 16;
                        default = 2;
                        description = "Maximum concurrent fetch sources (hedge budget).";
                      };
                      availabilityTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 300;
                        description = "TTL for availability/manifest hints in seconds.";
                      };
                      availabilityMaxEntries = lib.mkOption {
                        type = lib.types.ints.between 1 100000;
                        default = 1024;
                        description = "Maximum retained availability hints.";
                      };
                      requestTimeoutSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 30;
                        description = "Per-request peer/upstream fetch timeout in seconds.";
                      };
                      quarantineSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 60;
                        description = "Failed-source quarantine/backoff in seconds.";
                      };
                    };
                  };
                  default = { };
                  description = "Client-side peer/upstream fetch and source-selection bounds.";
                };
                peer = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Enable the optional Tier 1b bounded, evictable peer-cache role (no pins).";
                      };
                      maxBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 1073741824;
                        description = "Hard Tier 1b peer-cache byte quota (fail-closed).";
                      };
                      maxDiskPercent = lib.mkOption {
                        type = lib.types.nullOr (lib.types.ints.between 1 90);
                        default = null;
                        description = "Optional Tier 1b peer-cache filesystem percentage cap.";
                      };
                      namespaces = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Namespaces allowed to be cached/served by Tier 1b (required when enabled).";
                      };
                      allowStorePaths = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Explicit Tier 0 cache store-path allowlist (cache-only; empty allows any valid local path in an authorized namespace grant).";
                      };
                      ttlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 86400;
                        description = "Tier 1b entry TTL in seconds.";
                      };
                      maxConcurrentRequests = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 8;
                        description = "Per-peer concurrent request cap for Tier 1b serving.";
                      };
                      maxRequestsPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Per-peer Tier 1b request rate cap (0 = unlimited).";
                      };
                      maxBytesPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Per-peer Tier 1b bandwidth cap in bytes/second (0 = unlimited).";
                      };
                      maxManifests = lib.mkOption {
                        type = lib.types.ints.between 1 100000;
                        default = 4096;
                        description = "Maximum cached Tier 1b manifests.";
                      };
                      evictionPolicy = lib.mkOption {
                        type = lib.types.enum [ "lru" "fifo" ];
                        default = "lru";
                        description = "Deterministic Tier 1b admission/eviction policy (never pins).";
                      };
                    };
                  };
                  default = { };
                  description = "Optional Tier 1b bounded, evictable peer-cache role (`[cache.peer]`; no pins).";
                };
                seeding = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      wavePreference = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Prefer authorized Tier 0 peers from earlier activated rollout waves.";
                      };
                      rolloutWave = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.unsigned;
                        default = null;
                        description = "Configured rollout wave of this node (advisory hint coordinate).";
                      };
                      rollback = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Rollback window: prefer previous-generation Tier 0 hints, then Tier 2 fallback.";
                      };
                      maxChunksPerPeer = lib.mkOption {
                        type = lib.types.ints.between 1 100000;
                        default = 64;
                        description = "Maximum chunks assigned to one peer per fetch round.";
                      };
                      maxParallelChunksPerPeer = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 4;
                        description = "Maximum concurrent chunk streams per peer.";
                      };
                      publishAvailability = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Publish local Tier 0 availability hints after import/activation.";
                      };
                    };
                  };
                  default = { };
                  description = "Rollout-aware peer seeding preference hints (`[cache.seeding]`).";
                };
                prefetch = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Enable explicit policy-gated cache prefetch operations (off by default).";
                      };
                      namespaces = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Namespaces where prefetch is allowed (required when enabled).";
                      };
                      allowStore = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Allow prefetch to fetch/import into the local Nix store (seed nodes).";
                      };
                      allowTier1b = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Allow prefetch to fill the bounded Tier 1b peer cache without importing.";
                      };
                      maxPaths = lib.mkOption {
                        type = lib.types.ints.between 1 4096;
                        default = 256;
                        description = "Maximum root paths per prefetch request.";
                      };
                    };
                  };
                  default = { };
                  description = "Explicit policy-gated prefetch destination rules (`[cache.prefetch]`).";
                };
                signing = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      primaryKey = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = "Preferred active Nix cache signing key id.";
                      };
                      overlapKeys = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Additional active overlap/secondary signing key ids kept alongside the primary.";
                      };
                    };
                  };
                  default = { };
                  description = "Primary/overlap signing-key selection for rotation (`[cache.signing]`).";
                };
                buildThrough = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Enable policy-gated build-through via trusted builder `exec.build` on cache misses.";
                      };
                      namespaces = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Namespaces allowed to trigger build-through (required when enabled).";
                      };
                      builders = lib.mkOption {
                        type = lib.types.listOf (
                          lib.types.submodule {
                            options = {
                              nodeId = lib.mkOption {
                                type = nodeIdType;
                                description = "Trusted builder node id (64 lowercase hex).";
                              };
                              endpoint = lib.mkOption {
                                type = lib.types.str;
                                description = "Explicit builder Iroh endpoint ticket.";
                              };
                              capabilities = lib.mkOption {
                                type = lib.types.listOf lib.types.str;
                                default = [ "exec.build" "store.serve" ];
                                description = "Capabilities required from the builder (must include exec.build and store.serve).";
                              };
                              namespaces = lib.mkOption {
                                type = lib.types.listOf lib.types.str;
                                default = [ ];
                                description = "Namespaces this builder may build for (empty = all build-through namespaces).";
                              };
                              maxConcurrentBuilds = lib.mkOption {
                                type = lib.types.nullOr (lib.types.ints.between 1 64);
                                default = null;
                                description = "Per-builder concurrent build cap.";
                              };
                              maxRequestsPerSec = lib.mkOption {
                                type = lib.types.nullOr lib.types.ints.unsigned;
                                default = null;
                                description = "Per-builder requests/second cap (0 = unlimited).";
                              };
                              timeoutSecs = lib.mkOption {
                                type = lib.types.nullOr lib.types.ints.positive;
                                default = null;
                                description = "Per-builder build timeout override in seconds.";
                              };
                            };
                          }
                        );
                        default = [ ];
                        description = "Explicit trusted builder nodes for build-through.";
                      };
                      maxConcurrentBuilds = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 2;
                        description = "Maximum concurrent build-through operations.";
                      };
                      maxRequestsPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Global build-through requests/second cap (0 = unlimited).";
                      };
                      timeoutSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 600;
                        description = "Build-through timeout in seconds.";
                      };
                      negativeCacheTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 60;
                        description = "Failed-build negative-cache TTL in seconds.";
                      };
                      negativeCacheMaxEntries = lib.mkOption {
                        type = lib.types.ints.between 1 100000;
                        default = 256;
                        description = "Maximum negative-cache entries.";
                      };
                      recursionBudget = lib.mkOption {
                        type = lib.types.ints.between 1 256;
                        default = 32;
                        description = "Maximum closure traversal depth when verifying built outputs.";
                      };
                      allowedDerivers = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Explicit derivation store-path allowlist (empty = trust policy only).";
                      };
                      allowedStorePaths = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Explicit output store-path allowlist (empty = trust policy only).";
                      };
                      minFreeBytes = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Minimum free cache-storage bytes required before dispatch.";
                      };
                      signOutputs = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Sign built outputs with active cache signing keys.";
                      };
                    };
                  };
                  default = { };
                  description = "Policy-gated build-through configuration (`[cache.build_through]`).";
                };
                signingKeyPaths = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = ''
                    Absolute paths to Nix cache signing key files (mode 0600).
                    Keys are read at runtime and never included in config
                    output, logs or schemas.
                  '';
                };
                storage = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      backend = lib.mkOption {
                        type = lib.types.enum [ "local" "s3" ];
                        default = "local";
                        description = "Cache object-storage backend (`local` default or optional S3-compatible).";
                      };
                      s3 = lib.mkOption {
                        type = lib.types.submodule {
                          options = {
                            endpoint = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "S3-compatible HTTP(S) origin (no path, query, fragment or userinfo).";
                            };
                            bucket = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "S3-compatible bucket name.";
                            };
                            prefix = lib.mkOption {
                              type = lib.types.str;
                              default = "";
                              description = "Optional object key prefix without leading/trailing slash.";
                            };
                            region = lib.mkOption {
                              type = lib.types.str;
                              default = "us-east-1";
                              description = "SigV4 region.";
                            };
                            pathStyle = lib.mkOption {
                              type = lib.types.bool;
                              default = false;
                              description = "Use path-style S3 addressing (`endpoint/bucket/key`).";
                            };
                            accessKeyIdFile = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "Absolute path to a 0600 file containing the S3 access key id.";
                            };
                            secretAccessKeyFile = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "Absolute path to a 0600 file containing the S3 secret access key.";
                            };
                            accessKeyIdEnv = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "Environment variable name containing the S3 access key id.";
                            };
                            secretAccessKeyEnv = lib.mkOption {
                              type = lib.types.nullOr lib.types.str;
                              default = null;
                              description = "Environment variable name containing the S3 secret access key.";
                            };
                            timeoutSecs = lib.mkOption {
                              type = lib.types.ints.between 1 3600;
                              default = 30;
                              description = "S3 request timeout in seconds.";
                            };
                            connectTimeoutSecs = lib.mkOption {
                              type = lib.types.ints.between 1 3600;
                              default = 5;
                              description = "S3 connection timeout in seconds.";
                            };
                            maxRetries = lib.mkOption {
                              type = lib.types.ints.between 0 10;
                              default = 3;
                              description = "S3 retry count for transient failures.";
                            };
                            retryBackoffMs = lib.mkOption {
                              type = lib.types.ints.between 0 60000;
                              default = 200;
                              description = "Base S3 retry backoff in milliseconds.";
                            };
                            multipartThresholdBytes = lib.mkOption {
                              type = lib.types.ints.positive;
                              default = 8388608;
                              description = "Object size threshold for S3 multipart upload.";
                            };
                            multipartPartSizeBytes = lib.mkOption {
                              type = lib.types.ints.positive;
                              default = 8388608;
                              description = "S3 multipart part size (at least 5 MiB).";
                            };
                            readYourWrites = lib.mkOption {
                              type = lib.types.bool;
                              default = true;
                              description = "Confirm each S3 write with a bounded HEAD visibility/ETag check.";
                            };
                          };
                        };
                        default = { };
                        description = "S3-compatible backend settings (`[cache.storage.s3]`).";
                      };
                    };
                  };
                  default = { };
                  description = "Optional S3-compatible object storage backend (`[cache.storage]`).";
                };
                scrub = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Enable periodic background cache scrub.";
                      };
                      intervalSecs = lib.mkOption {
                        type = lib.types.ints.between 1 2592000;
                        default = 86400;
                        description = "Seconds between periodic scrub runs.";
                      };
                      verifyVariants = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Verify cached HTTP variants during scrub.";
                      };
                      autoRepair = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Automatically repair detected issues after a periodic scrub.";
                      };
                    };
                  };
                  default = { };
                  description = "Periodic cache scrub/self-heal schedule (`[cache.scrub]`).";
                };
                upstreamHttpCaches = lib.mkOption {
                  type = lib.types.listOf (
                    lib.types.submodule {
                      options = {
                        baseUrl = lib.mkOption {
                          type = lib.types.str;
                          description = "Upstream HTTP binary-cache base URL.";
                        };
                        timeoutSecs = lib.mkOption {
                          type = lib.types.nullOr lib.types.ints.positive;
                          default = null;
                          description = "Optional request timeout in seconds.";
                        };
                      };
                    }
                  );
                  default = [ ];
                  description = "Optional explicit upstream HTTP binary caches for read-through fallback.";
                };
                chunking = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      min = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 65536;
                        description = "Minimum FastCDC chunk size.";
                      };
                      avg = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 262144;
                        description = "Average chunk size (power of two).";
                      };
                      max = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 1048576;
                        description = "Maximum FastCDC chunk size.";
                      };
                    };
                  };
                  default = { };
                  description = "Versioned FastCDC v1 chunking parameters.";
                };
                quota = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 10737418240;
                        description = "Maximum stored bytes per namespace.";
                      };
                      maxManifests = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 100000;
                        description = "Maximum active manifests per namespace.";
                      };
                      maxChunks = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 1000000;
                        description = "Maximum distinct chunks per namespace.";
                      };
                      maxPins = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 10000;
                        description = "Maximum pins per namespace.";
                      };
                    };
                  };
                  default = { };
                  description = "Hard fail-closed namespace quotas.";
                };
                limits = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxNarBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 8589934592;
                        description = "Maximum raw NAR size in bytes.";
                      };
                      maxChunkBytes = lib.mkOption {
                        type = lib.types.ints.between 1 1048576;
                        default = 1048576;
                        description = "Maximum chunk size in bytes (<=1 MiB).";
                      };
                      maxChunks = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 633102;
                        description = "Maximum chunks per manifest (aligned with maxManifestBytes / minimum descriptor size).";
                      };
                      maxManifestBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 67108864;
                        description = "Maximum canonical manifest size in bytes.";
                      };
                      maxNarinfoBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 1048576;
                        description = "Maximum narinfo document size in bytes.";
                      };
                      maxClosurePaths = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 100000;
                        description = "Maximum closure references per manifest.";
                      };
                    };
                  };
                  default = { };
                  description = "Cache validation/storage bounds.";
                };
                trust = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      trustedNixKeys = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Trusted Nix public keys (`<name>:<base64>`).";
                      };
                      trustedBuilders = lib.mkOption {
                        type = lib.types.listOf nodeIdType;
                        default = [ ];
                        description = "Trusted builder node ids (64 lowercase hex).";
                      };
                      requireManifestSignature = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Require a valid node/manifest signature.";
                      };
                      requireNixSignatures = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Require a trusted Nix signature on non-CA paths.";
                      };
                      allowUnsigned = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Explicit development-mode bypass for unsigned content.";
                      };
                      conflictPolicy = lib.mkOption {
                        type = lib.types.enum [ "reject" "quarantine" "allow_content_addressed" ];
                        default = "reject";
                        description = "Same-path different-NAR conflict policy.";
                      };
                      proofOfPossession = lib.mkOption {
                        type = lib.types.enum [ "disabled" "require_on_duplicate" ];
                        default = "require_on_duplicate";
                        description = "Proof-of-possession policy for deduplicated pushes.";
                      };
                      requireClosureComplete = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Require references to already exist in the namespace.";
                      };
                    };
                  };
                  default = { };
                  description = "Namespace trust, conflict and proof-of-possession policy.";
                };
                http = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = "Enable the opt-in HTTP binary-cache listener.";
                      };
                      listen = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = "Explicit listen address (`IP:port`, required when enabled).";
                      };
                      readPolicy = lib.mkOption {
                        type = lib.types.enum [ "public" "authenticated" ];
                        default = "authenticated";
                        description = "Read authentication policy (writes are always authenticated).";
                      };
                      authFile = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = "Absolute path to the hashed HTTP auth file (mode 0600).";
                      };
                      allowAgentTokens = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Allow daemon-issued agent tokens as bearer credentials.";
                      };
                      maxBodyBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 8589934592;
                        description = "Maximum HTTP request body size in bytes.";
                      };
                      rateLimitPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 1000;
                        description = "Global HTTP requests-per-second limit (0 disables).";
                      };
                      maxConcurrentRequests = lib.mkOption {
                        type = lib.types.ints.between 1 1024;
                        default = 64;
                        description = "Maximum in-flight HTTP requests.";
                      };
                      stagingTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 3600;
                        description = "HTTP upload staging TTL in seconds.";
                      };
                      priority = lib.mkOption {
                        type = lib.types.ints.between (-32768) 32767;
                        default = 30;
                        description = "nix-cache-info Priority value.";
                      };
                    };
                  };
                  default = { };
                  description = "Opt-in HTTP binary-cache frontend.";
                };
              };
            };
            default = { };
            description = ''
              Namespace-scoped cache engine configuration (chunk store,
              manifests, GC/pins, trust/signing and optional HTTP listener).
            '';
          };
          store = lib.mkOption {
            type = lib.types.submodule {
              options = {
                nixStoreRoot = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Optional local Nix store root passed as `--store` (for
                    tests or custom stores); unset uses the system store.
                  '';
                };
                stateDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Optional absolute shared store-path state directory
                    (defaults to `<state.root>/shared/store`).
                  '';
                };
                serve = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = ''
                          Enable core store-path serving (also requires the
                          `store.serve` capability).
                        '';
                      };
                      servePaths = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = ''
                          Static roots published for serving at startup.
                        '';
                      };
                      maxConcurrentExports = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 4;
                        description = "Maximum concurrent on-demand NAR exports/chunk streams.";
                      };
                      maxRequestsPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Request rate cap (0 = unlimited).";
                      };
                      maxBandwidthBytesPerSec = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Bandwidth cap in bytes/second (0 = unlimited).";
                      };
                      manifestCacheEntries = lib.mkOption {
                        type = lib.types.ints.between 1 4096;
                        default = 256;
                        description = "Bounded served manifest metadata cache entries.";
                      };
                      tempDir = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = "Optional absolute temporary directory for NAR export/assembly.";
                      };
                    };
                  };
                  default = { };
                  description = "Core store-path serving policy.";
                };
                trust = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      trustedNodes = lib.mkOption {
                        type = lib.types.listOf nodeIdType;
                        default = [ ];
                        description = "Explicit node ids allowed as pull sources (empty denies all).";
                      };
                      trustedNixKeys = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Trusted Nix public keys in `<name>:<base64>` form (unique names).";
                      };
                      revokedNixKeys = lib.mkOption {
                        type = lib.types.listOf lib.types.str;
                        default = [ ];
                        description = "Revoked Nix keys: `<name>` or `<name>:<base64>` pinned (wins over trust).";
                      };
                      requireManifestSignature = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Require signed closure pages and path manifests from the source node.";
                      };
                      requireNixSignatures = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Require a trusted, non-revoked Nix signature on non-CA paths.";
                      };
                      contentAddressedExempt = lib.mkOption {
                        type = lib.types.bool;
                        default = true;
                        description = "Exempt content-addressed (`ca` present) paths from Nix signature requirements.";
                      };
                    };
                  };
                  default = { };
                  description = "Pull/serve trust policy.";
                };
                limits = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxChunkBytes = lib.mkOption {
                        type = lib.types.ints.between 1 1048576;
                        default = 1048576;
                        description = "Maximum raw chunk size (at most 1 MiB).";
                      };
                      maxChunks = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 2532409;
                        description = "Maximum chunks per path manifest (aligned with maxManifestBytes / minimum descriptor size).";
                      };
                      maxManifestBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 268435456;
                        description = "Maximum canonical manifest size in bytes.";
                      };
                      maxNarBytes = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Optional per-path NAR size guardrail (0 = unlimited; never a closure cap).";
                      };
                      maxClosurePaths = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 1000000;
                        description = "Maximum paths in one closure graph.";
                      };
                      maxReferencesPerPath = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 100000;
                        description = "Maximum references per store path.";
                      };
                      maxClosurePageEntries = lib.mkOption {
                        type = lib.types.ints.between 1 4096;
                        default = 1024;
                        description = "Maximum entries in one closure page.";
                      };
                      maxChunkRequestEntries = lib.mkOption {
                        type = lib.types.ints.between 1 4096;
                        default = 64;
                        description = "Maximum chunk indices in one chunk request.";
                      };
                      maxClosureSpoolBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 268435456;
                        description = "Maximum cumulative closure spool and offset-index metadata bytes.";
                      };
                      maxPlanMetadataBytes = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 536870912;
                        description = "Maximum cumulative closure plan metadata (state/count/edge/ready) bytes.";
                      };
                    };
                  };
                  default = { };
                  description = "Path/manifest/protocol limits.";
                };
                transfer = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxParallelPaths = lib.mkOption {
                        type = lib.types.ints.between 1 16;
                        default = 2;
                        description = "Maximum paths imported concurrently.";
                      };
                      maxParallelChunks = lib.mkOption {
                        type = lib.types.ints.between 1 64;
                        default = 8;
                        description = "Maximum chunk streams/fetches in flight per path.";
                      };
                      maxSources = lib.mkOption {
                        type = lib.types.ints.between 1 8;
                        default = 8;
                        description = "Maximum ordered sources per pull request.";
                      };
                      requestTimeoutSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 30;
                        description = "Per-request timeout in seconds.";
                      };
                      pathTimeoutSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 3600;
                        description = "Per-path timeout in seconds.";
                      };
                      quarantineSecs = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 60;
                        description = "Quarantine TTL for failed sources in seconds.";
                      };
                      retryAttempts = lib.mkOption {
                        type = lib.types.ints.between 0 16;
                        default = 2;
                        description = "Retry attempts per source/operation.";
                      };
                    };
                  };
                  default = { };
                  description = "Transfer/flight policy.";
                };
                staging = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      maxBytes = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 0;
                        description = "Hard staging byte quota (0 = use disk-percent budget only).";
                      };
                      maxDiskPercent = lib.mkOption {
                        type = lib.types.ints.between 1 90;
                        default = 50;
                        description = "Disk-percent budget (1..=90).";
                      };
                      minFreeBytes = lib.mkOption {
                        type = lib.types.ints.unsigned;
                        default = 1073741824;
                        description = "Minimum free bytes preserved on the filesystem.";
                      };
                      ttlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 3600;
                        description = "Staging operation/chunk TTL in seconds.";
                      };
                      maxConcurrentTransfers = lib.mkOption {
                        type = lib.types.ints.between 1 256;
                        default = 4;
                        description = "Maximum concurrent staging transfers.";
                      };
                      cleanupIntervalSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 30;
                        description = "Periodic cleanup interval in seconds.";
                      };
                    };
                  };
                  default = { };
                  description = "Shared bounded store-path staging policy.";
                };
                cleanup = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      tempTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 3600;
                        description = "Temporary file TTL in seconds.";
                      };
                      staleLeaseTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 86400;
                        description = "Stale GC-root lease TTL in seconds.";
                      };
                      publishedRootTtlSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 86400;
                        description = "Published root registration TTL in seconds.";
                      };
                    };
                  };
                  default = { };
                  description = "Cleanup TTLs for temp files, stale leases and published roots.";
                };
              };
            };
            default = { };
            description = ''
              Core store-path distribution configuration (`[store]`).
            '';
          };
          audit = lib.mkOption {
            type = lib.types.submodule {
              options = {
                forward = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      peer = lib.mkOption {
                        type = lib.types.nullOr lib.types.str;
                        default = null;
                        description = ''
                          Configured `[peers.<name>]` target for signed audit
                          forwarding; null disables forwarding.
                        '';
                      };
                      intervalSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 5;
                        description = ''
                          Background audit forwarding flush interval in seconds.
                        '';
                      };
                      maxRecords = lib.mkOption {
                        type = lib.types.ints.between 1 1024;
                        default = 64;
                        description = ''
                          Maximum records per forwarding batch.
                        '';
                      };
                      retryBackoffSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 5;
                        description = ''
                          Initial retry backoff in seconds.
                        '';
                      };
                      maxBackoffSecs = lib.mkOption {
                        type = lib.types.ints.positive;
                        default = 300;
                        description = ''
                          Maximum retry backoff in seconds.
                        '';
                      };
                    };
                  };
                  default = { };
                  description = ''
                    Signed audit forwarding settings.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Audit forwarding configuration.
            '';
          };
          policy = lib.mkOption {
            type = lib.types.submodule {
              options = {
                trustAnchors = lib.mkOption {
                  type = lib.types.listOf nodeIdType;
                  default = [ ];
                  description = ''
                    Trusted policy signer anchors (64 lowercase hex).
                  '';
                };
              };
            };
            default = { };
            description = ''
              Policy trust anchors.
            '';
          };
          integrations = lib.mkOption {
            type = lib.types.submodule {
              options = {
                reconcile = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = ''
                    Reconcile declared integrations in the daemon loop,
                    independently of the GitOps worker.
                  '';
                };
                maxParallel = lib.mkOption {
                  type = lib.types.ints.between 1 16;
                  default = 2;
                  description = ''
                    Maximum concurrent integration workers spawned by the
                    daemon.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Integration reconciliation loop configuration. Declared
              integrations live under `services.nod.integrations`; provider
              adapter plugin runners live under `node.providers`.
            '';
          };
          providers = lib.mkOption {
            type = lib.types.submodule {
              options = {
                configDir = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = ''
                    Directory holding provider adapter plugin manifests and
                    configurations.
                  '';
                };
                enabled = lib.mkOption {
                  type = lib.types.listOf (
                    lib.types.submodule {
                      options = {
                        name = lib.mkOption {
                          type = lib.types.str;
                          description = ''
                            Provider adapter plugin name.
                          '';
                        };
                        command = lib.mkOption {
                          type = lib.types.nullOr lib.types.str;
                          default = null;
                          description = ''
                            Provider adapter executable path.
                          '';
                        };
                        settingsFile = lib.mkOption {
                          type = lib.types.nullOr lib.types.str;
                          default = null;
                          description = ''
                            Provider adapter settings file path.
                          '';
                        };
                        capabilities = lib.mkOption {
                          type = lib.types.listOf capabilityIdType;
                          default = [ ];
                          description = ''
                            Capabilities this provider adapter plugin offers.
                          '';
                        };
                      };
                    }
                  );
                  default = [ ];
                  description = ''
                    Explicitly enabled provider adapter plugin runners.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Provider adapter plugin runner configuration (node capability
              plugins, not declared fleet integrations).
            '';
          };
          build = lib.mkOption {
            type = lib.types.nullOr (
              lib.types.submodule {
                options = {
                  adapters = lib.mkOption {
                    type = lib.types.listOf (lib.types.strMatching "^[a-z0-9][a-z0-9._-]*$");
                    default = [ ];
                    description = ''
                      Enabled build-system adapter ids (open ids such as `nix`).
                      Required when runtime builder config is rendered; unknown
                      adapters fail closed at runtime.
                    '';
                  };
                  slots = lib.mkOption {
                    type = lib.types.ints.between 1 1024;
                    default = 1;
                    description = ''
                      Maximum concurrent build steps on this builder.
                    '';
                  };
                  leaseTtlSecs = lib.mkOption {
                    type = lib.types.ints.between 1 604800;
                    default = 60;
                    description = ''
                      Distributed build lease lifetime in seconds.
                    '';
                  };
                  leaseRenewIntervalSecs = lib.mkOption {
                    type = lib.types.ints.between 1 604799;
                    default = 20;
                    description = ''
                      Build lease renewal interval in seconds (less than TTL).
                    '';
                  };
                  maxParallel = lib.mkOption {
                    type = lib.types.ints.between 1 1024;
                    default = 4;
                    description = ''
                      Default scheduler maximum parallel build steps.
                    '';
                  };
                  maxRetries = lib.mkOption {
                    type = lib.types.ints.between 0 64;
                    default = 2;
                    description = ''
                      Default retry budget per build step.
                    '';
                  };
                  stepTimeoutSecs = lib.mkOption {
                    type = lib.types.ints.between 1 604800;
                    default = 1800;
                    description = ''
                      Default per-step timeout in seconds.
                    '';
                  };
                  minFreeBytes = lib.mkOption {
                    type = lib.types.ints.unsigned;
                    default = 268435456;
                    description = ''
                      Minimum free local store bytes before accepting work.
                    '';
                  };
                  campaignRetentionSecs = lib.mkOption {
                    type = lib.types.ints.between 1 31536000;
                    default = 604800;
                    description = ''
                      Campaign state retention in seconds.
                    '';
                  };
                  pullMode = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Enable outbound pull/claim mode for this builder (no
                      inbound listener required).
                    '';
                  };
                  defaultVerification = lib.mkOption {
                    type = lib.types.enum [
                      "trusted-builder"
                      "content-addressed"
                      "rebuild-verify"
                    ];
                    default = "trusted-builder";
                    description = ''
                      Default distributed build verification policy.
                    '';
                  };
                  batching = lib.mkOption {
                    type = lib.types.submodule {
                      options = {
                        enabled = lib.mkOption {
                          type = lib.types.bool;
                          default = false;
                          description = ''
                            Enable batching of small ready build steps.
                          '';
                        };
                        maxStepsPerBatch = lib.mkOption {
                          type = lib.types.ints.between 1 1024;
                          default = 16;
                          description = ''
                            Maximum steps per batch lease.
                          '';
                        };
                        maxTotalSlots = lib.mkOption {
                          type = lib.types.ints.between 1 1024;
                          default = 8;
                          description = ''
                            Maximum total slots consumed by one batch.
                          '';
                        };
                      };
                    };
                    default = { };
                    description = ''
                      Scheduler step batching policy.
                    '';
                  };
                  coordinatorQuotas = lib.mkOption {
                    type = lib.types.attrsOf (lib.types.ints.between 1 1024);
                    default = { };
                    description = ''
                      Explicit per-coordinator slot grants/quotas keyed by
                      coordinator actor/authority id (`node:<hex>` or authority
                      id) for federated shared builders.
                    '';
                  };
                  platforms = lib.mkOption {
                    type = lib.types.listOf (lib.types.strMatching "^[a-z0-9][a-z0-9._+-]*$");
                    default = [ pkgs.stdenv.hostPlatform.system ];
                    description = ''
                      Open platform/system labels this builder executes.
                    '';
                  };
                  features = lib.mkOption {
                    type = lib.types.listOf (lib.types.strMatching "^[a-z0-9][a-z0-9._+-]*$");
                    default = [ ];
                    description = ''
                      Open feature labels this builder advertises (for example
                      `big-parallel`, `kvm`).
                    '';
                  };
                  adapterSettings = lib.mkOption {
                    type = lib.types.attrsOf lib.types.str;
                    default = { };
                    description = ''
                      Open adapter-local planner settings (for example
                      `rebuild_verify_names = "leaf parent"` for Nix explicit
                      rebuild-verifiability opt-in). Secret-like keys are
                      rejected by strict validation.
                    '';
                  };
                };
              }
            );
            default = null;
            description = ''
              Runtime distributed builder configuration (`[build]`, distinct
              from the flake per-host `options.nod.build`). When set, the
              module appends `build.execute`, `store.serve` and `store.pull`
              capabilities and renders the full strict `[build]` table into
              `node.toml`. Non-participating runtime nodes leave this null and
              receive no build capabilities.
            '';
          };
          gitops = lib.mkOption {
            type = lib.types.nullOr (
              lib.types.submodule {
                options = {
                  remote = lib.mkOption {
                    type = lib.types.str;
                    default = "origin";
                    description = ''
                      Git remote name.
                    '';
                  };
                  branch = lib.mkOption {
                    type = lib.types.str;
                    default = "main";
                    description = ''
                      Git branch to reconcile.
                    '';
                  };
                  flakePath = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Optional flake root for the worker.
                    '';
                  };
                  intervalSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 60;
                    description = ''
                      Reconciliation interval in seconds (minimum 15).
                    '';
                  };
                  gateIntervalSecs = lib.mkOption {
                    type = lib.types.ints.unsigned;
                    default = 15;
                    description = ''
                      Remote-head gate interval in seconds; 0 disables it.
                    '';
                  };
                  offlineBackoffSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 60;
                    description = ''
                      First offline retry delay in seconds.
                    '';
                  };
                  offlineBackoffMaxSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 1800;
                    description = ''
                      Maximum offline retry delay in seconds.
                    '';
                  };
                  goneAfterSecs = lib.mkOption {
                    type = lib.types.ints.unsigned;
                    default = 86400;
                    description = ''
                      Seconds offline before a host is reported gone; 0 disables.
                    '';
                  };
                  jitterPercent = lib.mkOption {
                    type = lib.types.ints.between 0 50;
                    default = 10;
                    description = ''
                      Random spread applied to intervals, in percent.
                    '';
                  };
                  targets = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ ];
                    description = ''
                      Explicit target host names/globs selected by this worker.
                    '';
                  };
                  all = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Select every discovered host.
                    '';
                  };
                  tag = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Select hosts carrying this tag.
                    '';
                  };
                  role = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Select hosts with this role.
                    '';
                  };
                  strategy = lib.mkOption {
                    type = lib.types.enum [ "all" "canary" "batch" ];
                    default = "batch";
                    description = ''
                      Rollout strategy.
                    '';
                  };
                  batchSize = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 1;
                    description = ''
                      Wave size for the batch strategy.
                    '';
                  };
                  concurrency = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 4;
                    description = ''
                      Maximum in-flight hosts.
                    '';
                  };
                  failFast = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Abort the rollout on the first failed host.
                    '';
                  };
                  autoRollback = lib.mkOption {
                    type = lib.types.bool;
                    default = true;
                    description = ''
                      Roll an unhealthy host back to its previous generation.
                    '';
                  };
                  canaryHoldSecs = lib.mkOption {
                    type = lib.types.ints.unsigned;
                    default = 0;
                    description = ''
                      Seconds to hold the canary before promoting remaining waves.
                    '';
                  };
                  requireCanaryHealthy = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Require the canary to be healthy before promoting.
                    '';
                  };
                  allowDowngrade = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Allow a non-descendant revision to be integrated.
                    '';
                  };
                  requireSignature = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Require a verified signature on the integrated revision.
                    '';
                  };
                  lastHosts = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ ];
                    description = ''
                      Hosts deployed after every other target.
                    '';
                  };
                  releaseAuthorizationsDir = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Absolute path to a local directory of customer-signed
                      release authorization documents (`customer_held`
                      targets). Coordinator scope only; at most 256 files of at
                      most 1 MiB each.
                    '';
                  };
                  build = lib.mkOption {
                    type = lib.types.submodule {
                      options = {
                        pool = lib.mkOption {
                          type = lib.types.listOf lib.types.str;
                          default = [ ];
                          description = ''
                            Ordered builder selectors: exact host, `tag:<tag>`,
                            `role:<role>`, `local`, `target`.
                          '';
                        };
                        allowSelfBuild = lib.mkOption {
                          type = lib.types.bool;
                          default = true;
                          description = ''
                            Allow a target to build its own closure.
                          '';
                        };
                        allowLocalFallback = lib.mkOption {
                          type = lib.types.bool;
                          default = true;
                          description = ''
                            Allow local executor fallback as final candidate.
                          '';
                        };
                        maxParallel = lib.mkOption {
                          type = lib.types.ints.positive;
                          default = 4;
                          description = ''
                            Maximum concurrent builder groups (also bounds
                            distributed campaign parallelism).
                          '';
                        };
                        distributed = lib.mkOption {
                          type = lib.types.enum [ "off" "auto" "required" ];
                          default = "off";
                          description = ''
                            Distributed graph build mode: `off` keeps the
                            existing single-builder closure path unchanged;
                            `auto` falls back deterministically before building;
                            `required` fails typed instead of falling back.
                          '';
                        };
                        verification = lib.mkOption {
                          type = lib.types.enum [
                            "trusted-builder"
                            "content-addressed"
                            "rebuild-verify"
                          ];
                          default = "trusted-builder";
                          description = ''
                            Required verification policy for distributed builds.
                            Non-default verification without distributed build
                            is rejected.
                          '';
                        };
                      };
                    };
                    default = { };
                    description = ''
                      Builder pool placement and distributed build settings.
                    '';
                  };
                  pull = lib.mkOption {
                    type = lib.types.submodule {
                      options = {
                        enabled = lib.mkOption {
                          type = lib.types.bool;
                          default = false;
                          description = ''
                            Enable the target-side signed pull permit executor.
                          '';
                        };
                        actions = lib.mkOption {
                          type = lib.types.listOf (lib.types.enum [ "switch" "test" "boot" "rollback" ]);
                          default = [ "switch" ];
                          description = ''
                            Actions accepted from signed pull permits.
                          '';
                        };
                        localRollback = lib.mkOption {
                          type = lib.types.nullOr lib.types.bool;
                          default = null;
                          description = ''
                            Roll back to the captured running closure after a
                            failing post-activation health verdict (ADR-098).
                            Null derives the default from
                            `nod.deviceProfile.enable` (true for device
                            profiles, false for existing pull targets); an
                            explicit true/false wins.
                          '';
                        };
                      };
                    };
                    default = { };
                    description = ''
                      Pull permit executor settings.
                    '';
                  };
                };
              }
            );
            default = null;
            description = ''
              Optional GitOps worker configuration. Presence with a scope
              (targets/all/tag/role) enables the coordinator worker; a
              pull-only configuration runs the target permit executor.
            '';
          };
          coordinator = lib.mkOption {
            type = lib.types.nullOr (
              lib.types.submodule {
                options = {
                  enabled = lib.mkOption {
                    type = lib.types.bool;
                    default = false;
                    description = ''
                      Whether the coordinator role is enabled.
                    '';
                  };
                  nodeId = lib.mkOption {
                    type = lib.types.nullOr nodeIdType;
                    default = null;
                    description = ''
                      Coordinator NodeId (64 lowercase hex).
                    '';
                  };
                  addresses = lib.mkOption {
                    type = lib.types.listOf lib.types.str;
                    default = [ ];
                    description = ''
                      Coordinator addresses/tickets.
                    '';
                  };
                  trustAnchor = lib.mkOption {
                    type = lib.types.nullOr nodeIdType;
                    default = null;
                    description = ''
                      Pinned coordinator trust anchor (64 lowercase hex).
                    '';
                  };
                  enrollment = lib.mkOption {
                    type = lib.types.submodule {
                      options = {
                        enabled = lib.mkOption {
                          type = lib.types.bool;
                          default = false;
                          description = ''
                            Enable the coordinator enrollment registry and
                            remote enrollment protocol handler.
                          '';
                        };
                        pendingTtlSecs = lib.mkOption {
                          type = lib.types.int;
                          default = 86400;
                          description = ''
                            Pending device retention in seconds
                            (3600..=2592000).
                          '';
                        };
                        maxPendingDevices = lib.mkOption {
                          type = lib.types.int;
                          default = 1024;
                          description = ''
                            Maximum pending devices (1..=10000).
                          '';
                        };
                        maxTokens = lib.mkOption {
                          type = lib.types.int;
                          default = 4096;
                          description = ''
                            Maximum retained token records (1..=65536).
                          '';
                        };
                        rateLimitPerMinute = lib.mkOption {
                          type = lib.types.int;
                          default = 10;
                          description = ''
                            Per-node-id enrollment requests per minute
                            (1..=600).
                          '';
                        };
                      };
                    };
                    default = { };
                    description = ''
                      Coordinator enrollment registry settings.
                    '';
                  };
                };
              }
            );
            default = null;
            description = ''
              Optional coordinator peer configuration.
            '';
          };
          authority = lib.mkOption {
            type = lib.types.nullOr (
              lib.types.submodule {
                options = {
                  kind = lib.mkOption {
                    type = lib.types.enum [
                      "platform"
                      "coordinator"
                      "local_gitops"
                      "customer_held"
                    ];
                    description = ''
                      Desired-state authority kind.
                    '';
                  };
                  coordinatorNodeId = lib.mkOption {
                    type = lib.types.nullOr nodeIdType;
                    default = null;
                    description = ''
                      Coordinator NodeId when `kind = coordinator` or
                      `customer_held` (64 lowercase hex).
                    '';
                  };
                  tenant = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Tenant binding for platform authority.
                    '';
                  };
                  authorizationKeys = lib.mkOption {
                    type = lib.types.listOf nodeIdType;
                    default = [ ];
                    description = ''
                      Customer authorization public keys (`2..=16` distinct
                      Ed25519 keys) for `kind = customer_held`.
                    '';
                  };
                  maxValidityDays = lib.mkOption {
                    type = lib.types.nullOr (lib.types.ints.between 1 365);
                    default = null;
                    description = ''
                      Local validity cap in days for `customer_held`; null
                      leaves the Rust default of 30.
                    '';
                  };
                };
              }
            );
            default = null;
            description = ''
              Optional desired-state authority configuration.
            '';
          };
          lease = lib.mkOption {
            type = lib.types.nullOr (
              lib.types.submodule {
                options = {
                  ttlSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 60;
                    description = ''
                      Lease lifetime in seconds.
                    '';
                  };
                  renewIntervalSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 20;
                    description = ''
                      Renew interval in seconds.
                    '';
                  };
                };
              }
            );
            default = null;
            description = ''
              Optional desired-state lease configuration.
            '';
          };
          exec = lib.mkOption {
            type = lib.types.submodule {
              options = {
                command = lib.mkOption {
                  type = lib.types.submodule {
                    options = {
                      enabled = lib.mkOption {
                        type = lib.types.bool;
                        default = false;
                        description = ''
                          Enable the optional argv-only `exec.command`
                          capability (disabled by default; no PTY, no MCP
                          exposure).
                        '';
                      };
                      timeoutSecs = lib.mkOption {
                        type = lib.types.nullOr lib.types.ints.positive;
                        default = null;
                        description = ''
                          Per-command timeout in seconds.
                        '';
                      };
                    };
                  };
                  default = { };
                  description = ''
                    Optional `exec.command` settings.
                  '';
                };
              };
            };
            default = { };
            description = ''
              Optional command execution capability.
            '';
          };
        };
      };
      default = { };
      description = ''
        Unified node runtime configuration (strict TOML schema shared with
        `NodeConfig`). Rendered to `/etc/nod/node.toml` and passed to the
        daemon as `--node-config`. Capabilities are explicit opt-ins; there
        are no implicit all-capable defaults.
      '';
    };

  };

  config = {
    # When policyFile is set, install it as the mandatory system policy path
    # unless it already points there. The daemon's --policy flag remains the
    # local layer; the loader deduplicates identical canonical paths.
    environment.etc."nod/policy.toml" = lib.mkIf (
      cfg.enable && cfg.policyFile != null && cfg.policyFile != "/etc/nod/policy.toml"
    ) {
      source = cfg.policyFile;
      mode = "0644";
    };

    # Generated node config from options.nod.node (same strict schema as
    # NodeConfig; no secrets: enrollment tokens are file paths only).
    environment.etc."nod/node.toml" = lib.mkIf cfg.enable {
      source = nodeConfigFile;
      mode = "0644";
    };

    # Device-local health contract for pull-enabled targets (ADR-098).
    environment.etc."nod/health.json" = lib.mkIf (
      cfg.enable && node.gitops != null && node.gitops.pull.enabled
    ) {
      source = healthContractFile;
      mode = "0644";
    };

    # One service user + one service group by default. Operators that override
    # `daemon.user` / `daemon.group` manage those accounts themselves.
    users.groups = lib.mkIf (cfg.enable && cfg.group == "nod") {
      nod = { };
    };
    users.users = lib.mkIf (cfg.enable && cfg.user == "nod") {
      nod = {
        isSystemUser = true;
        group = cfg.group;
        home = cfg.stateDir;
        createHome = false;
        shell = pkgs.shadow;
        description = "nod node runtime service user";
      };
    };

    assertions = [
      {
        assertion = !cfg.enable || cfg.package != null;
        message = "options.nod.daemon.package must be set when options.nod.daemon.enable is true";
      }
      {
        assertion = !cfg.enable || node.state.root == cfg.stateDir;
        message = "options.nod.node.state.root must match options.nod.daemon.stateDir";
      }
      {
        assertion = !gitopsHasScope || node.gitops.flakePath != null || cfg.flakePath != null;
        message = "options.nod.node.gitops scope requires node.gitops.flakePath or options.nod.daemon.flakePath";
      }
      {
        assertion = node.gitops == null || gitopsHasScope || node.gitops.pull.enabled;
        message = "options.nod.node.gitops must declare a scope (targets/all/tag/role) or enable gitops.pull";
      }
      {
        assertion = node.gitops == null || !node.gitops.pull.enabled || node.authority != null;
        message = "options.nod.node.gitops.pull.enabled requires options.nod.node.authority";
      }
      {
        assertion = !node.integrations.reconcile || cfg.flakePath != null || cfg.configFile != null;
        message = "options.nod.node.integrations.reconcile requires options.nod.daemon.flakePath or options.nod.daemon.configFile";
      }
      {
        assertion = node.transport.iroh.standalonePortRange == null
          || node.transport.iroh.standalonePortRange.start <= node.transport.iroh.standalonePortRange.end;
        message = "options.nod.node.transport.iroh.standalonePortRange.start must be <= end";
      }
      {
        assertion = node.transport.iroh.standalonePortRange == null
          || (node.transport.iroh.standalonePortRange.end - node.transport.iroh.standalonePortRange.start + 1) <= 16;
        message = "options.nod.node.transport.iroh.standalonePortRange must span at most 16 ports";
      }
      {
        assertion = node.transport.iroh.standalonePortRange == null
          || node.transport.iroh.port == 0
          || node.transport.iroh.port < node.transport.iroh.standalonePortRange.start
          || node.transport.iroh.port > node.transport.iroh.standalonePortRange.end;
        message = "options.nod.node.transport.iroh.standalonePortRange must not include transport.iroh.port";
      }
      {
        assertion = !node.cache.peer.enabled || node.cache.peer.namespaces != [ ];
        message = "options.nod.node.cache.peer.namespaces must not be empty when cache.peer.enabled = true";
      }
      {
        assertion = !node.cache.prefetch.enabled || node.cache.prefetch.namespaces != [ ];
        message = "options.nod.node.cache.prefetch.namespaces must not be empty when cache.prefetch.enabled = true";
      }
      {
        assertion = !node.cache.prefetch.enabled || node.cache.prefetch.allowStore || node.cache.prefetch.allowTier1b;
        message = "options.nod.node.cache.prefetch must allow store or tier1b when enabled";
      }
      {
        assertion = node.cache.storage.backend != "s3"
          || (node.cache.storage.s3.endpoint != null && node.cache.storage.s3.bucket != null);
        message = "options.nod.node.cache.storage.s3 endpoint and bucket are required when backend = s3";
      }
      {
        assertion = node.cache.storage.backend != "s3"
          || ((node.cache.storage.s3.accessKeyIdFile != null && node.cache.storage.s3.secretAccessKeyFile != null
               && node.cache.storage.s3.accessKeyIdEnv == null && node.cache.storage.s3.secretAccessKeyEnv == null)
              || (node.cache.storage.s3.accessKeyIdEnv != null && node.cache.storage.s3.secretAccessKeyEnv != null
               && node.cache.storage.s3.accessKeyIdFile == null && node.cache.storage.s3.secretAccessKeyFile == null));
        message = "options.nod.node.cache.storage.s3 must configure exactly one credential reference mode (file pair or env pair)";
      }
      {
        assertion = node.cache.storage.backend != "local"
          || (node.cache.storage.s3.endpoint == null && node.cache.storage.s3.bucket == null
              && node.cache.storage.s3.prefix == "" && node.cache.storage.s3.region == "us-east-1"
              && node.cache.storage.s3.pathStyle == false
              && node.cache.storage.s3.accessKeyIdFile == null && node.cache.storage.s3.secretAccessKeyFile == null
              && node.cache.storage.s3.accessKeyIdEnv == null && node.cache.storage.s3.secretAccessKeyEnv == null
              && node.cache.storage.s3.timeoutSecs == 30 && node.cache.storage.s3.connectTimeoutSecs == 5
              && node.cache.storage.s3.maxRetries == 3 && node.cache.storage.s3.retryBackoffMs == 200
              && node.cache.storage.s3.multipartThresholdBytes == 8388608
              && node.cache.storage.s3.multipartPartSizeBytes == 8388608
              && node.cache.storage.s3.readYourWrites == true);
        message = "options.nod.node.cache.storage.s3 must stay default when backend = local";
      }
      {
        assertion = !node.cache.buildThrough.enabled || node.cache.buildThrough.namespaces != [ ];
        message = "options.nod.node.cache.buildThrough.namespaces must not be empty when cache.buildThrough.enabled = true";
      }
      {
        assertion = !node.cache.buildThrough.enabled || node.cache.buildThrough.builders != [ ];
        message = "options.nod.node.cache.buildThrough.builders must not be empty when cache.buildThrough.enabled = true";
      }
      {
        assertion = lib.all (builder: builtins.elem "exec.build" builder.capabilities && builtins.elem "store.serve" builder.capabilities) node.cache.buildThrough.builders;
        message = "options.nod.node.cache.buildThrough.builders capabilities must include exec.build and store.serve";
      }
      {
        assertion = node.build == null || node.build.adapters != [ ];
        message = "options.nod.node.build requires at least one adapter in node.build.adapters";
      }
      {
        assertion = node.build == null || node.store.serve.enabled;
        message = "options.nod.node.build requires node.store.serve.enabled = true";
      }
      {
        assertion = !node.store.serve.enabled || builtins.elem "store.serve" nodeCapabilitiesEnabled;
        message = "options.nod.node.store.serve.enabled requires the store.serve capability";
      }
      {
        assertion = node.gitops == null || !node.gitops.pull.enabled || builtins.elem "store.pull" nodeCapabilitiesEnabled;
        message = "options.nod.node.gitops.pull.enabled requires the store.pull capability";
      }
      {
        assertion = node.gitops == null || !node.gitops.pull.enabled || node.identity.keyPath != null || node.identity.nodeId != null;
        message = "options.nod.node.gitops.pull.enabled requires node identity configuration";
      }
      {
        assertion = node.gitops == null || !node.gitops.pull.enabled || node.transport.iroh.enabled;
        message = "options.nod.node.gitops.pull.enabled requires transport.iroh.enabled = true";
      }
      {
        assertion = node.gitops == null || node.gitops.releaseAuthorizationsDir == null || lib.hasPrefix "/" node.gitops.releaseAuthorizationsDir;
        message = "options.nod.node.gitops.releaseAuthorizationsDir must be an absolute path";
      }
      {
        assertion = node.gitops == null || node.gitops.releaseAuthorizationsDir == null || gitopsHasScope;
        message = "options.nod.node.gitops.releaseAuthorizationsDir requires a coordinator gitops scope";
      }
      {
        assertion = !authorityCustomerHeld || (node.authority.coordinatorNodeId != null);
        message = "options.nod.node.authority.kind = customer_held requires authority.coordinatorNodeId";
      }
      {
        assertion = !authorityCustomerHeld || (builtins.length node.authority.authorizationKeys >= 2 && builtins.length node.authority.authorizationKeys <= 16);
        message = "options.nod.node.authority.authorizationKeys requires 2..=16 keys in customer-held mode";
      }
      {
        assertion = !authorityCustomerHeld || builtins.length (lib.unique node.authority.authorizationKeys) == builtins.length node.authority.authorizationKeys;
        message = "options.nod.node.authority.authorizationKeys must be distinct";
      }
      {
        assertion = !authorityCustomerHeld || !(builtins.elem node.authority.coordinatorNodeId node.authority.authorizationKeys)
          && !(builtins.elem node.authority.coordinatorNodeId authorityAnchors);
        message = "options.nod.node.authority.coordinatorNodeId must not overlap authorization keys, identity, trust anchors, peers or coordinator anchors in customer-held mode";
      }
      {
        assertion = !authorityCustomerHeld || !(lib.any (key: builtins.elem key authorityAnchors) node.authority.authorizationKeys);
        message = "options.nod.node.authority.authorizationKeys must not overlap identity, trust anchors, peers or coordinator anchors in customer-held mode";
      }
      {
        assertion = !authorityCustomerHeld || node.enrollment.coordinatorNodeId == null || node.enrollment.coordinatorNodeId == node.authority.coordinatorNodeId;
        message = "options.nod.node.enrollment.coordinatorNodeId must equal authority.coordinatorNodeId in customer-held mode";
      }
      {
        assertion = !authorityCustomerHeld || node.policy.trustAnchors == [ ];
        message = "options.nod.node.authority.kind = customer_held rejects policy.trustAnchors";
      }
      {
        assertion = authorityCustomerHeld || (node.authority == null || (node.authority.authorizationKeys == [ ] && node.authority.maxValidityDays == null));
        message = "options.nod.node.authority.authorizationKeys and maxValidityDays are only valid with authority.kind = customer_held";
      }
      {
        assertion = !authorityCustomerHeld || (node.gitops != null && node.gitops.pull.enabled && !gitopsHasScope);
        message = "options.nod.node.authority.kind = customer_held requires gitops.pull.enabled = true and no gitops coordinator scope";
      }
      {
        assertion = !authorityCustomerHeld || !(builtins.elem "rollback" node.gitops.pull.actions);
        message = "options.nod.node.authority.kind = customer_held rejects gitops.pull.actions rollback";
      }
      {
        assertion = !authorityCustomerHeld || !node.integrations.reconcile;
        message = "options.nod.node.authority.kind = customer_held rejects integrations.reconcile = true";
      }
      {
        assertion = !authorityCustomerHeld || (!builderRoleEnabled && !(builtins.any (role: lib.toLower role == "builder") node.roles));
        message = "options.nod.node.authority.kind = customer_held rejects builder configuration and builder roles";
      }
      {
        assertion = !authorityCustomerHeld || (!node.store.serve.enabled && !(builtins.elem "store.serve" nodeCapabilitiesEnabled));
        message = "options.nod.node.authority.kind = customer_held rejects store.serve configuration";
      }
      {
        assertion = !authorityCustomerHeld || (builtins.elem "desired.gitops" nodeCapabilitiesEnabled
          && builtins.elem "store.pull" nodeCapabilitiesEnabled
          && builtins.elem "exec.health" nodeCapabilitiesEnabled
          && builtins.elem "exec.status" nodeCapabilitiesEnabled
          && builtins.elem "exec.activate" nodeCapabilitiesEnabled);
        message = "options.nod.node.authority.kind = customer_held requires desired.gitops, store.pull, exec.health, exec.status and exec.activate capabilities";
      }
      {
        assertion = !authorityCustomerHeld || !localRollbackEffective || builtins.elem "exec.rollback" nodeCapabilitiesEnabled;
        message = "options.nod.node.authority.kind = customer_held with effective local rollback requires the exec.rollback capability";
      }
      {
        assertion = !storePullCapabilityEnabled || nodeIdentityConfigured;
        message = "options.nod.node.capabilities.enabled store.pull requires node identity configuration";
      }
      {
        assertion = !storePullCapabilityEnabled || node.transport.iroh.enabled;
        message = "options.nod.node.capabilities.enabled store.pull requires transport.iroh.enabled = true";
      }
      {
        assertion = !builderRoleEnabled || nodeIdentityConfigured;
        message = "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires node identity configuration";
      }
      {
        assertion = !builderRoleEnabled || node.transport.iroh.enabled;
        message = "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires transport.iroh.enabled = true";
      }
      {
        assertion = node.gitops == null || node.gitops.build.distributed == "off" || node.build != null;
        message = "options.nod.node.gitops.build.distributed requires options.nod.node.build";
      }
      {
        assertion = node.gitops == null || node.gitops.build.distributed != "off" || node.gitops.build.verification == "trusted-builder";
        message = "options.nod.node.gitops.build.verification requires distributed = auto or required";
      }
      {
        assertion = node.gitops == null || node.gitops.build.distributed != "required" || node.build != null;
        message = "options.nod.node.gitops.build.distributed = required requires a configured build adapter";
      }
      {
        assertion = node.enrollment.retryIntervalSecs >= 1 && node.enrollment.retryIntervalSecs <= 300;
        message = "options.nod.node.enrollment.retryIntervalSecs must be 1..=300";
      }
      {
        assertion = node.enrollment.maxBackoffSecs >= node.enrollment.retryIntervalSecs && node.enrollment.maxBackoffSecs <= 3600;
        message = "options.nod.node.enrollment.maxBackoffSecs must be >= retryIntervalSecs and <= 3600";
      }
      {
        assertion = node.enrollment.coordinatorNodeId == null || node.enrollment.trustAnchor == null || node.enrollment.coordinatorNodeId == node.enrollment.trustAnchor;
        message = "options.nod.node.enrollment.coordinatorNodeId and enrollment.trustAnchor must match when both are set";
      }
      {
        assertion = node.enrollment.displayLabel == null
          || (builtins.stringLength node.enrollment.displayLabel >= 1
              && builtins.stringLength node.enrollment.displayLabel <= 64
              && builtins.match ".*[[:cntrl:]].*" node.enrollment.displayLabel == null);
        message = "options.nod.node.enrollment.displayLabel must be 1..=64 printable characters without control characters";
      }
      {
        assertion = !node.enrollment.remote || enrollmentRemoteConfigured;
        message = "options.nod.node.enrollment.remote = true requires tokenFile, coordinator pin, coordinatorAddresses, node identity, transport.iroh.enabled and trust tenant/trustDomain";
      }
      {
        assertion = !coordinatorEnrollmentEnabled || node.coordinator.enabled;
        message = "options.nod.node.coordinator.enrollment.enabled requires options.nod.node.coordinator.enabled = true";
      }
      {
        assertion = node.coordinator == null || !node.coordinator.enrollment.enabled || node.coordinator.nodeId != null;
        message = "options.nod.node.coordinator.enrollment.enabled requires options.nod.node.coordinator.nodeId";
      }
      {
        assertion = !coordinatorEnrollmentEnabled || node.identity.nodeId == null || node.coordinator.nodeId == node.identity.nodeId;
        message = "options.nod.node.coordinator.nodeId must equal options.nod.node.identity.nodeId when coordinator.enrollment.enabled = true";
      }
      {
        assertion = !coordinatorEnrollmentEnabled || (node.trust.tenant != null && node.trust.tenant != "" && node.trust.trustDomain != null && node.trust.trustDomain != "");
        message = "options.nod.node.coordinator.enrollment.enabled requires trust.tenant and trust.trustDomain";
      }
      {
        assertion = node.coordinator == null
          || (node.coordinator.enrollment.pendingTtlSecs >= 3600 && node.coordinator.enrollment.pendingTtlSecs <= 2592000);
        message = "options.nod.node.coordinator.enrollment.pendingTtlSecs must be 3600..=2592000";
      }
      {
        assertion = node.coordinator == null
          || (node.coordinator.enrollment.maxPendingDevices >= 1 && node.coordinator.enrollment.maxPendingDevices <= 10000);
        message = "options.nod.node.coordinator.enrollment.maxPendingDevices must be 1..=10000";
      }
      {
        assertion = node.coordinator == null
          || (node.coordinator.enrollment.maxTokens >= 1 && node.coordinator.enrollment.maxTokens <= 65536);
        message = "options.nod.node.coordinator.enrollment.maxTokens must be 1..=65536";
      }
      {
        assertion = node.coordinator == null
          || (node.coordinator.enrollment.rateLimitPerMinute >= 1 && node.coordinator.enrollment.rateLimitPerMinute <= 600);
        message = "options.nod.node.coordinator.enrollment.rateLimitPerMinute must be 1..=600";
      }
    ];

    # State layout (H3): root 0750 (not group-writable), private 0700 and
    # shared 2770 (setgid) owned by the service account. The daemon also
    # repairs/migrates the layout on start; tmpfiles covers boot ordering.
    systemd.tmpfiles.rules = lib.optionals (stateDirectory != null) [
      "d ${cfg.stateDir} 0750 ${cfg.user} ${cfg.group} -"
      "d ${cfg.stateDir}/private 0700 ${cfg.user} ${cfg.group} -"
      "d ${cfg.stateDir}/shared 2770 ${cfg.user} ${cfg.group} -"
    ];

    systemd.services."nod-daemon" = lib.mkIf cfg.enable {
      description = "Nod node runtime daemon";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${packageBin} daemon ${lib.concatStringsSep " " flags}";
        RuntimeDirectory = "nod";
        RuntimeDirectoryMode = "0750";
        # Keep /run/nod across daemon stop/restart so the durable activation
        # record/logs and deployment lock file survive a self-activation; the
        # flock itself is released when the process exits.
        RuntimeDirectoryPreserve = "yes";
        StateDirectoryMode = "0750";
        UMask = "0007";
        Restart = "on-failure";
        KillSignal = "SIGTERM";
        TimeoutStopSec = cfg.timeoutStopSec;
        User = cfg.user;
        Group = cfg.group;
        SupplementaryGroups = [ cfg.group ];
        Environment = [
          "HOME=${cfg.stateDir}"
        ];
      }
      // lib.optionalAttrs (cfg.flakePath != null) {
        WorkingDirectory = cfg.flakePath;
      }
      // lib.optionalAttrs (stateDirectory != null) {
        StateDirectory = stateDirectory;
      }
      // lib.optionalAttrs (cfg.environmentFiles != [ ]) {
        EnvironmentFile = map escapeArg cfg.environmentFiles;
      };
      path = [
        pkgs.bash
        pkgs.coreutils
        pkgs.gawk
        pkgs.git
        pkgs.nix
        pkgs.util-linux
      ];
    };
  };
}