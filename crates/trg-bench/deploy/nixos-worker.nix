{ config, lib, pkgs, ... }:

{
  # Dedicated bare-metal NixOS profile for <0.5% variance trg worker nodes.
  boot.kernelParams = [
    "isolcpus=2-7"
    "nohz_full=2-7"
    "rcu_nocbs=2-7"
    "intel_pstate=passive"
  ];

  powerManagement.cpuFreqGovernor = "performance";
  swapDevices = lib.mkForce [ ];

  users.users.trg-worker = {
    isSystemUser = true;
    group = "trg-worker";
    home = "/var/lib/trg-worker";
    createHome = true;
  };
  users.groups.trg-worker = { };

  systemd.services.trg-worker = {
    description = "trg single-tenant bare-metal worker";
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      User = "trg-worker";
      Group = "trg-worker";
      WorkingDirectory = "/var/lib/trg-worker";
      # Provision TRG_WORKER_TOKEN in /etc/trg-worker.env (chmod 0640 root:trg-worker).
      EnvironmentFile = "/etc/trg-worker.env";
      ExecStart = "${pkgs.util-linux}/bin/taskset -c 2-7 /usr/local/bin/trg worker --listen 127.0.0.1:7700";
      NoNewPrivileges = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
      ReadWritePaths = [ "/var/lib/trg-worker" ];
      Restart = "always";
      RestartSec = 2;
    };
  };
}
