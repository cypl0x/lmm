{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.lmm;
  inherit (lib)
    mkEnableOption
    mkOption
    mkIf
    types
    ;

  settingsFile = pkgs.writeText "lmm-config.json" (builtins.toJSON cfg.settings);
in
{
  options.services.lmm = {
    enable = mkEnableOption "the lmm peer-to-peer build server";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.lmm;
      defaultText = lib.literalExpression "lmm.packages.\${system}.lmm";
      description = "The lmm package to use.";
    };

    network = mkOption {
      type = types.str;
      default = "public";
      example = "acme-corp";
      description = ''
        Named network to join. Peers only discover others using the same name.

        This is not a secret — anyone who guesses the name can join the topic.
        Use {option}`services.lmm.allowedPeers` to control who may actually
        submit builds.
      '';
    };

    maxJobs = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      description = ''
        Maximum concurrent builds accepted from the network. When null, lmm
        derives a value from the machine, leaving headroom for its owner.
      '';
    };

    cores = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      description = "Cores each accepted build may use.";
    };

    minFreeMemory = mkOption {
      type = types.str;
      default = "2G";
      description = "Refuse new builds when free memory falls below this.";
    };

    minFreeDisk = mkOption {
      type = types.str;
      default = "10G";
      description = "Refuse new builds when free store space falls below this.";
    };

    maxBuildTime = mkOption {
      type = types.nullOr types.str;
      default = "4h";
      description = "Kill builds that exceed this duration. Null means no limit.";
    };

    allowedPeers = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "9f2a91cc" ];
      description = ''
        Peer ids permitted to submit builds. Full ids or unambiguous prefixes.

        When empty, any peer may submit — appropriate for a machine you are
        deliberately donating to a public network, and unwise otherwise.
      '';
    };

    deniedPeers = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Peer ids refused regardless of {option}`allowedPeers`.";
    };

    extraFeatures = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "cuda" ];
      description = ''
        Extra Nix system features to advertise beyond those detected
        automatically. Use for capabilities lmm cannot probe for, such as a
        licensed toolchain.
      '';
    };

    bootstrapPeers = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        Peer ids to seed gossip with. Not needed on a LAN, where peers find
        each other over mDNS, but required to reach a network across the
        internet — gossip cannot bootstrap itself.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Open the mDNS port so peers on the local network can discover this
        machine. Not needed for internet peers, which connect through iroh's
        relays and hole punching.
      '';
    };

    settings = mkOption {
      type = types.attrs;
      default = { };
      internal = true;
      description = "Assembled configuration, written to the service's config file.";
    };
  };

  config = mkIf cfg.enable {
    services.lmm.settings = {
      network = {
        inherit (cfg) network;
        bootstrap = cfg.bootstrapPeers;
        relay = true;
        port = 0;
      };
      serve = {
        autostart = true;
        allow_peers = cfg.allowedPeers;
        deny_peers = cfg.deniedPeers;
        extra_features = cfg.extraFeatures;
      };
    };

    systemd.services.lmm = {
      description = "lmm peer-to-peer build server";
      documentation = [ "https://github.com/wolfhard/lmm" ];

      after = [
        "network-online.target"
        "nix-daemon.service"
      ];
      wants = [ "network-online.target" ];
      requires = [ "nix-daemon.service" ];
      wantedBy = [ "multi-user.target" ];

      # lmm shells out to nix, which must be on PATH.
      path = [
        config.nix.package
        pkgs.util-linux
      ];

      environment = {
        LMM_HOME = "/var/lib/lmm";
        RUST_LOG = lib.mkDefault "info";
      };

      preStart = ''
        install -Dm600 ${settingsFile} /var/lib/lmm/config/config.json
      '';

      serviceConfig = {
        ExecStart =
          let
            args = lib.concatStringsSep " " (
              lib.optional (cfg.maxJobs != null) "--max-jobs ${toString cfg.maxJobs}"
              ++ lib.optional (cfg.cores != null) "--cores ${toString cfg.cores}"
              ++ [ "--min-free-memory ${cfg.minFreeMemory}" ]
              ++ [ "--min-free-disk ${cfg.minFreeDisk}" ]
              ++ lib.optional (cfg.maxBuildTime != null) "--max-build-time ${cfg.maxBuildTime}"
            );
          in
          "${lib.getExe cfg.package} serve ${args}";

        # A build server that dies should come back; builds it was running are
        # lost either way, and peers will simply reschedule.
        Restart = "on-failure";
        RestartSec = "10s";

        DynamicUser = true;
        StateDirectory = "lmm";
        StateDirectoryMode = "0700";

        # The node's secret key is its identity on the network; anyone who can
        # read it can impersonate this machine.
        UMask = "0077";

        # lmm itself only needs to talk to the network and to the nix daemon.
        # The builds it accepts are sandboxed by nix, in the daemon's own
        # process, not this one — so this service can be locked down hard
        # without constraining what it can build.
        NoNewPrivileges = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
          "~@resources"
        ];
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
          "AF_NETLINK"
        ];

        # The daemon socket is how every build actually happens.
        BindReadOnlyPaths = [ "/nix/var/nix/daemon-socket" ];
      };
    };

    networking.firewall = mkIf cfg.openFirewall {
      allowedUDPPorts = [ 5353 ];
    };

    # Builds run through the daemon, so it must be able to reach substituters
    # and have enough sandbox capacity for concurrent jobs.
    nix.settings = {
      trusted-users = lib.mkDefault [ "root" ];
    };

    assertions = [
      {
        assertion = cfg.network != "";
        message = "services.lmm.network must not be empty.";
      }
      {
        assertion = cfg.allowedPeers != [ ] || cfg.network != "public";
        message = ''
          services.lmm has an empty allowedPeers list on the "public" network,
          which lets any peer on the internet submit builds to this machine.

          Either restrict it with services.lmm.allowedPeers, or move it to a
          private network name. If donating this machine publicly is genuinely
          intended, set services.lmm.allowedPeers = [ "*" ] to say so
          explicitly.
        '';
      }
    ];
  };
}
