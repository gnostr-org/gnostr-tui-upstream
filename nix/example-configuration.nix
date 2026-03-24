# Example NixOS configurations using ngit-indexer module
#
# Usage:
#   1. Add to your server's flake.nix inputs:
#      inputs.ngit-indexer.url = "github:DanConwayDev/ngit-indexer";
#
#   2. Import the module in your configuration:
#      imports = [ inputs.ngit-indexer.nixosModules.default ];
#
#   3. Configure one or more instances (examples below)

{ inputs, ... }:

{
  imports = [ inputs.ngit-indexer.nixosModules.default ];

  # ============================================================================
  # EXAMPLE 1: Single Instance Configuration
  # ============================================================================

  services.ngit-indexer.production = {
    enable = true;
    relayDomain = "indexer.example.com";

    # Network
    bindAddress = "127.0.0.1";
    port = 3000;

    # Storage
    dataDir = "/persistent/ngit-indexer";

    # Identity
    relayName = "My Git Nostr Indexer";
    relayDescription =
      "Indexing Git repository announcements from across the Nostr network";
    relayPubkey = "npub1...";
    relayContact = "admin@example.com";

    # Sync
    bootstrapRelay = "wss://relay.damus.io";

    # Logging
    logLevel = "info"; # Options: trace, debug, info, warn, error
  };

  # Caddy reverse proxy for production instance
  services.caddy.virtualHosts."indexer.example.com" = {
    extraConfig = ''
      reverse_proxy 127.0.0.1:3000
    '';
  };

  # ============================================================================
  # EXAMPLE 2: Multiple Instances on Same Server
  # ============================================================================

  # Uncomment to run multiple instances:

  # # Production instance
  # services.ngit-indexer.prod = {
  #   enable = true;
  #   relayDomain = "indexer.example.com";
  #   port = 3000;
  #   dataDir = "/persistent/ngit-indexer-prod";
  #   bootstrapRelay = "wss://relay.damus.io";
  #   logLevel = "info";
  # };
  #
  # # Staging instance with in-memory database
  # services.ngit-indexer.staging = {
  #   enable = true;
  #   relayDomain = "indexer-staging.example.com";
  #   port = 3001;
  #   dataDir = "/persistent/ngit-indexer-staging";
  #   databaseBackend = "memory";
  #   logLevel = "debug";
  # };
  #
  # # Read-only instance with sync disabled
  # services.ngit-indexer.readonly = {
  #   enable = true;
  #   relayDomain = "indexer-ro.example.com";
  #   port = 3002;
  #   dataDir = "/persistent/ngit-indexer-readonly";
  #   syncDisabled = true;
  #   logLevel = "info";
  # };
  #
  # # Caddy configuration for multiple instances
  # services.caddy.virtualHosts = {
  #   "indexer.example.com" = {
  #     extraConfig = "reverse_proxy 127.0.0.1:3000";
  #   };
  #   "indexer-staging.example.com" = {
  #     extraConfig = "reverse_proxy 127.0.0.1:3001";
  #   };
  # };

  # ============================================================================
  # NOTES
  # ============================================================================

  # Instance names (e.g., "production", "prod", "staging") can be anything.
  # They are used for:
  #   - systemd service names: ngit-indexer-<name>
  #   - default user names: ngit-indexer-<name>
  #   - default data directories: /var/lib/ngit-indexer-<name>

  # Systemd service management:
  #   systemctl status ngit-indexer-production
  #   systemctl restart ngit-indexer-staging
  #   journalctl -u ngit-indexer-prod -f

  # Each instance runs as a separate user but shares the same group by default.
  # You can customize user/group per instance if needed.
}
