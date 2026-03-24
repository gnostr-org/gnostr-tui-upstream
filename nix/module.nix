{ config, lib, pkgs, ... }:

with lib;

let
  # Build ngit-indexer package (shared across all instances)
  ngit-indexer = pkgs.rustPlatform.buildRustPackage {
    pname = "ngit-indexer";
    version = "0.1.0";
    src = ../.;
    cargoLock = { lockFile = ../Cargo.lock; };

    nativeBuildInputs = with pkgs; [ pkg-config ];
    buildInputs = with pkgs; [ openssl ];

    doCheck = false;
  };

  # Per-instance options
  instanceOptions = { name, ... }: {
    options = {
      enable = mkEnableOption "this ngit-indexer instance";

      bindAddress = mkOption {
        type = types.str;
        default = "127.0.0.1";
        description = "IP address to bind to";
      };

      port = mkOption {
        type = types.port;
        default = 3000;
        description = "Port to listen on";
      };

      dataDir = mkOption {
        type = types.path;
        default = "/var/lib/ngit-indexer-${name}";
        description = "Directory for LMDB relay database storage";
      };

      databaseBackend = mkOption {
        type = types.enum [ "lmdb" "memory" ];
        default = "lmdb";
        description = ''
          Database backend type:
          - lmdb: LMDB backend (persistent, general purpose)
          - memory: In-memory database (fastest, no persistence)
        '';
      };

      relayDomain = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "indexer.example.com";
        description = ''
          Domain this relay is hosted on.
          Used to derive the default NIP-11 relay name (e.g. "example.com git nostr indexer").
        '';
      };

      relayName = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "My Git Nostr Indexer";
        description =
          "NIP-11 relay name (overrides the domain-derived default)";
      };

      relayDescription = mkOption {
        type = types.str;
        default =
          "A Nostr relay indexing Git repository announcements (kind 30617) and User GRASP Lists (kind 10317) from across the network";
        description = "NIP-11 relay description";
      };

      relayPubkey = mkOption {
        type = types.str;
        default = "";
        example = "npub1...";
        description = "NIP-11 operator pubkey (hex or npub)";
      };

      relayContact = mkOption {
        type = types.str;
        default = "";
        example = "admin@example.com";
        description = "NIP-11 operator contact";
      };

      maxConnections = mkOption {
        type = types.nullOr types.int;
        default = null;
        description =
          "Maximum concurrent WebSocket connections (default: unlimited, defers to OS/infrastructure limits)";
      };

      logLevel = mkOption {
        type = types.str;
        default = "info";
        example = "debug";
        description = ''
          Logging level for application logging.
          Can be a simple level (trace, debug, info, warn, error) or a filter expression.
          Examples: "info", "debug", "ngit_indexer=debug,hyper=info"
        '';
      };

      bootstrapRelay = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "wss://relay.damus.io";
        description =
          "Bootstrap relay URL for initial historical sync (optional)";
      };

      relayBlacklist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "wss://spam.example.com" "wss://bad.relay.net" ];
        description = "List of relay URLs to never sync from";
      };

      syncDisabled = mkOption {
        type = types.bool;
        default = false;
        description =
          "Disable the background sync agent (relay still accepts events normally)";
      };

      user = mkOption {
        type = types.str;
        default = "ngit-indexer-${name}";
        description = "User account under which this instance runs";
      };

      group = mkOption {
        type = types.str;
        default = "ngit-indexer";
        description = "Group under which this instance runs";
      };
    };
  };

  # Create systemd setup service to ensure directories exist before main service
  mkSetupService = name: cfg: {
    description = "Create data directories for ngit-indexer (${name})";
    before = [ "ngit-indexer-${name}.service" ];
    requiredBy = [ "ngit-indexer-${name}.service" ];

    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart =
        "${pkgs.bash}/bin/bash -c '${pkgs.coreutils}/bin/mkdir -p \"${cfg.dataDir}/relay\" && ${pkgs.coreutils}/bin/chown -R ${cfg.user}:${cfg.group} \"${cfg.dataDir}\" && ${pkgs.coreutils}/bin/chmod 750 \"${cfg.dataDir}\" \"${cfg.dataDir}/relay\"'";
    };
  };

  # Create systemd service config for an instance
  mkService = name: cfg: {
    description = "ngit-indexer Nostr relay (${name})";
    after = [ "network.target" "ngit-indexer-${name}-setup.service" ];
    requires = [ "ngit-indexer-${name}-setup.service" ];
    wantedBy = [ "multi-user.target" ];

    environment = {
      BIND_ADDRESS = "${cfg.bindAddress}:${toString cfg.port}";
      RELAY_DATA_PATH = "${cfg.dataDir}/relay";
      DATABASE_BACKEND = cfg.databaseBackend;
      RELAY_DESCRIPTION = cfg.relayDescription;
      RELAY_PUBKEY = cfg.relayPubkey;
      RELAY_CONTACT = cfg.relayContact;
      LOG_LEVEL = cfg.logLevel;
      RELAY_BLACKLIST = concatStringsSep "," cfg.relayBlacklist;
      SYNC_DISABLED = if cfg.syncDisabled then "true" else "false";
    } // optionalAttrs (cfg.relayDomain != null) {
      RELAY_DOMAIN = cfg.relayDomain;
    } // optionalAttrs (cfg.relayName != null) { RELAY_NAME = cfg.relayName; }
      // optionalAttrs (cfg.bootstrapRelay != null) {
        BOOTSTRAP_RELAY = cfg.bootstrapRelay;
      } // optionalAttrs (cfg.maxConnections != null) {
        MAX_CONNECTIONS = toString cfg.maxConnections;
      };

    serviceConfig = {
      Type = "simple";
      User = cfg.user;
      Group = cfg.group;

      WorkingDirectory = cfg.dataDir;

      ExecStart = "${ngit-indexer}/bin/ngit-indexer";

      Restart = "always";
      RestartSec = "10s";

      # Hardening
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      ReadWritePaths = [ cfg.dataDir ];

      ProtectKernelTunables = true;
      ProtectKernelModules = true;
      ProtectControlGroups = true;
      RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
      RestrictNamespaces = true;
      LockPersonality = true;
      RestrictRealtime = true;
      RestrictSUIDSGID = true;
      PrivateDevices = true;

      CapabilityBoundingSet = "";
      AmbientCapabilities = "";

      SystemCallFilter = [ "@system-service" "~@privileged" "~@resources" ];
      SystemCallErrorNumber = "EPERM";
    };
  };

  enabledInstances =
    filterAttrs (_: cfg: cfg.enable) config.services.ngit-indexer;

in {
  options.services.ngit-indexer = mkOption {
    type = types.attrsOf (types.submodule instanceOptions);
    default = { };
    description = ''
      ngit-indexer Nostr relay instances.

      Multiple instances can be configured with different ports and data directories.
      Each instance runs as a separate systemd service.
    '';
    example = literalExpression ''
      {
        production = {
          enable = true;
          relayDomain = "indexer.example.com";
          port = 3000;
          dataDir = "/persistent/ngit-indexer-production";
          bootstrapRelay = "wss://relay.damus.io";
        };
      }
    '';
  };

  config = mkIf (enabledInstances != { }) {
    # Create users for all enabled instances
    users.users = mapAttrs' (name: cfg:
      nameValuePair cfg.user {
        isSystemUser = true;
        group = cfg.group;
        description = "ngit-indexer service user (${name})";
        home = cfg.dataDir;
      }) enabledInstances;

    # Create shared group
    users.groups.ngit-indexer = { };

    # Create systemd services for all enabled instances
    systemd.services = (mapAttrs'
      (name: cfg: nameValuePair "ngit-indexer-${name}" (mkService name cfg))
      enabledInstances) // (mapAttrs' (name: cfg:
        nameValuePair "ngit-indexer-${name}-setup" (mkSetupService name cfg))
        enabledInstances);

    # Create data directories with proper ownership using tmpfiles
    systemd.tmpfiles.rules = flatten (mapAttrsToList (name: cfg: [
      "d ${dirOf cfg.dataDir} 0755 root root -"
      "d ${cfg.dataDir} 0750 ${cfg.user} ${cfg.group} -"
      "d ${cfg.dataDir}/relay 0750 ${cfg.user} ${cfg.group} -"
    ]) enabledInstances);
  };
}
