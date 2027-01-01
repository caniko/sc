{
  nixpkgs,
  system,
  pkgs,
  smartcoolModule,
  package,
  pklx,
}: let
  eval = extraModule:
    nixpkgs.lib.nixosSystem {
      inherit system;
      modules = [
        smartcoolModule
        ({lib, ...}: {
          nixpkgs.hostPlatform = system;
          boot.loader.grub.enable = false;
          fileSystems."/" = {
            device = lib.mkDefault "/dev/disk/by-label/nixos";
            fsType = "ext4";
          };
          system.stateVersion = "25.11";
          services.smartcool.package = package;
        })
        extraModule
      ];
    };

  basicSystem = eval {
    services.smartcool.enable = true;
    services.smartcool.settings = {
      poll_interval_ms = 2000;
      derivative = {
        window_size = 10;
        boost_threshold = 2.0;
        decay_rate = 0.5;
      };
      sensors = [
        {
          name = "cpu";
          hwmon = "k10temp";
          index = 1;
        }
      ];
      fans = [
        {
          name = "cpu-fan";
          hwmon = "nct6799";
          pwm_index = 2;
          topology = {
            position = "cpu_cooler";
            direction = "exhaust";
          };
          sensors = ["cpu"];
          curve = [
            {
              temp = 40;
              pwm = 100;
            }
            {
              temp = 90;
              pwm = 255;
            }
          ];
        }
      ];
    };
  };

  nvidiaSystem = eval {
    hardware.nvidia.package = pkgs.hello; # stand-in: only its store path is checked
    services.smartcool.enable = true;
    services.smartcool.settings = {
      poll_interval_ms = 2000;
      derivative = {
        window_size = 10;
        boost_threshold = 2.0;
        decay_rate = 0.5;
      };
    };
    services.smartcool.nvidia = [
      {
        device = "0000:01:00.0";
        hysteresis = 2;
        fans = [
          {
            index = 0;
            curve = [
              {
                temp = 40;
                percent = 30;
              }
              {
                temp = 80;
                percent = 100;
              }
            ];
          }
          {
            index = 1;
            disabled = true;
          }
        ];
      }
    ];
  };

  conflictingSystem = eval {
    services.smartcool.enable = true;
    services.thinkfan.enable = true;
    services.smartcool.settings = basicSystem.config.services.smartcool.settings;
  };

  dg2Point = temp_c: percent: {inherit temp_c percent;};
  dg2Board = pkgs.writeText "dg2-test-board.json" (builtins.toJSON {
    schema_version = 1;
    pci_vendor = 32902;
    pci_device = 22176;
    subsys_vendor = 32902;
    subsys_device = 4128;
    vbios_or_gsc_id = "fixture";
    dual_fan_verified = true;
    shared_tach = true;
    min_steady_percent = 35;
    max_hot_temp_c = 85;
    stall_rpm_threshold = 500;
    settle_seconds = 10;
    stock_fallback_verified = true;
    s3_invalidation_verified = true;
    reset_invalidation_verified = false;
    qualified_at_utc = "2026-01-01T00:00:00Z";
    notes = "Offline module test";
  });
  dg2Settings = {
    pci_bdf = "0000:0b:00.0";
    qualification_path = dg2Board;
    poll_interval_ms = 2000;
    overheat_temp_c = 88;
    stall_debounce_secs = 15;
    curve = [(dg2Point 40 35) (dg2Point 60 35) (dg2Point 85 100)];
  };
  dg2Cfg =
    (eval {
      services.thinkfan.enable = true;
      services.smartcool.intelDg2.enable = true;
      services.smartcool.intelDg2.settings = dg2Settings;
    }).config;
  dg2Unit = dg2Cfg.systemd.services.smartcool-intel-dg2;
  dg2Sleep = dg2Cfg.systemd.services.smartcool-intel-dg2-sleep;
  dg2Rejected = overrides: message:
    hasFailedAssertion (eval {
      services.smartcool.intelDg2.enable = true;
      services.smartcool.intelDg2.settings = dg2Settings // overrides;
    }) "services.smartcool.intelDg2.settings${message}";
  dg2ConfigFile =
    assert nixpkgs.lib.all (check: check.assertion) dg2Cfg.assertions;
    assert dg2Cfg.services.thinkfan.enable && !(dg2Cfg.systemd.services ? smartcool);
    assert !(basicCfg.systemd.services ? smartcool-intel-dg2);
    assert builtins.elem package dg2Cfg.environment.systemPackages;
    assert !(builtins.elem "thinkfan.service" dg2Unit.conflicts);
    assert builtins.elem "multi-user.target" dg2Unit.wantedBy;
    assert dg2Unit.serviceConfig.ExecStart == "${package}/bin/sc intel-dg2 supervise --config /etc/smartcool/intel-dg2.pkl";
    assert dg2Unit.serviceConfig.Type == "notify" && dg2Unit.serviceConfig.NotifyAccess == "main";
    assert dg2Unit.serviceConfig.RuntimeDirectoryPreserve == "yes";
    assert dg2Unit.serviceConfig.CapabilityBoundingSet == "";
    assert !(dg2Unit.serviceConfig.PrivateDevices or false) && !(dg2Unit.serviceConfig.ProtectKernelTunables or false);
    assert builtins.elem "sleep.target" dg2Sleep.wantedBy && builtins.elem "sleep.target" dg2Sleep.before;
    assert !dg2Sleep.unitConfig.DefaultDependencies && dg2Sleep.unitConfig.StopWhenUnneeded;
    assert dg2Sleep.serviceConfig.Type == "oneshot" && dg2Sleep.serviceConfig.RemainAfterExit;
    assert nixpkgs.lib.hasSuffix "/bin/true" dg2Sleep.serviceConfig.ExecStart;
    assert nixpkgs.lib.hasSuffix "/bin/systemctl try-restart --no-block smartcool-intel-dg2.service" dg2Sleep.serviceConfig.ExecStop;
    assert !(builtins.tryEval
      (eval {
        services.smartcool.intelDg2.enable = true;
        services.smartcool.intelDg2.settings = builtins.removeAttrs dg2Settings ["qualification_path"];
      }).config.environment.etc."smartcool/intel-dg2.pkl".text).success;
    assert dg2Rejected {curve = [];} ".curve requires 1 to 9 points";
    assert dg2Rejected {curve = builtins.genList (i: dg2Point (i + 50) 100) 10;} ".curve requires 1 to 9 points";
    assert dg2Rejected {curve = [(dg2Point 50 40) (dg2Point 50 100)];} ".curve requires strictly increasing temp_c";
    assert dg2Rejected {curve = [(dg2Point 40 50) (dg2Point 60 40) (dg2Point 85 100)];} ".curve requires nondecreasing percent";
    assert dg2Rejected {curve = [(dg2Point 85 99)];} ".curve must end at 100% by 85 °C";
    assert dg2Rejected {curve = [(dg2Point 86 100)];} ".curve must end at 100% by 85 °C";
    assert dg2Rejected {overheat_temp_c = 84;} ".overheat_temp_c must not be below the curve endpoint";
      dg2Cfg.environment.etc."smartcool/intel-dg2.pkl".source;

  curve = {
    fan = "CPU";
    temp = [30 40 50 60 70 80 90 100];
    pwm = [0 10 30 60 100 150 210 255];
  };

  asusdSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd = {
      enable = true;
      profiles = {
        balanced = [curve];
        quiet = [
          curve
          (curve // {fan = "GPU";})
        ];
      };
      laptopMode.fanStopTemp.CPU = 50;
    };
  };

  missingAsusdSystem = eval {
    services.smartcool.asusd = {
      enable = true;
      profiles.balanced = [curve];
    };
  };

  emptyProfilesSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd.enable = true;
  };

  unknownProfileSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd = {
      enable = true;
      profiles.turbo = [curve];
    };
  };

  invalidCurveSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd = {
      enable = true;
      profiles.balanced = [
        curve
        (curve
          // {
            temp = [30 40 50 60 70 80 90 90];
          })
      ];
    };
  };

  decreasingCurveSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd = {
      enable = true;
      profiles.balanced = [
        (curve
          // {
            pwm = [0 10 30 20 100 150 210 255];
          })
      ];
    };
  };

  hasConflictAssertion =
    nixpkgs.lib.any (
      assertion:
        !assertion.assertion
        && assertion.message == "services.smartcool and services.thinkfan cannot be enabled together"
    )
    conflictingSystem.config.assertions;

  hasFailedAssertion = systemConfig: message:
    nixpkgs.lib.any (
      assertion: !assertion.assertion && assertion.message == message
    )
    systemConfig.config.assertions;

  basicCfg = basicSystem.config;
  nvidiaCfg = nvidiaSystem.config;
  asusdCfg = asusdSystem.config;
  quietSystem = eval {
    services.asusd.enable = true;
    services.smartcool.asusd = {
      enable = true;
      profiles = nixpkgs.lib.genAttrs ["quiet" "balanced" "performance"] (_: [
        {
          fan = "CPU";
          temp = [40 50 55 60 65 75 85 90];
          pwm = [0 0 0 40 70 100 150 255];
        }
        {
          fan = "GPU";
          temp = [35 45 50 55 60 65 78 80];
          pwm = [0 0 0 0 45 90 150 255];
        }
      ]);
      quietControl = {
        enable = true;
        settings = {
          qualification_id = "module-fixture";
          hardware = {
            product = "fixture";
            board = "fixture";
            bios = "fixture";
            kernel = "fixture";
            nvidia_driver = "fixture";
            gpu_devices = ["fixture"];
          };
          gpu_pci_id = "0000:01:00.0";
          cpu_start_pwm = 40;
          gpu_start_pwm = 40;
          profiles = map (name: {
            inherit name;
            cpu_pwm_ceiling = 150;
            gpu_pwm_ceiling = 150;
            cpu_ppt = [15 25 35];
            gpu_clock_mhz = 1200;
          }) ["quiet" "balanced" "performance"];
        };
      };
    };
  };
  quietCfg = quietSystem.config;
  quietDaemonSystem = eval {
    services.smartcool.enable = true;
    services.smartcool.settings = {
      poll_interval_ms = 2000;
      hysteresis = 4;
      derivative = {
        enabled = false;
        window_size = 10;
        boost_threshold = 2.0;
        decay_rate = 0.5;
      };
      sensors = [
        {
          name = "cpu";
          hwmon = "k10temp";
          index = 1;
          smoothing_tau_s = 15.0;
          emergency_temp_c = 95.5;
        }
      ];
      fans = [
        {
          name = "case-fan";
          hwmon = "nct6799";
          pwm_index = 1;
          topology = {
            position = "front";
            direction = "intake";
          };
          sensors = ["cpu"];
          curve = [
            {
              temp = 55;
              pwm = 0;
            }
            {
              temp = 85;
              pwm = 0;
            }
            {
              temp = 95;
              pwm = 255;
            }
          ];
          spin_up_dwell_s = 25.0;
          max_pwm_step_per_sec = 5.0;
          min_start_pwm = 45;
          min_running_pwm = 30;
        }
      ];
    };
  };
  quietDaemonCfg = quietDaemonSystem.config;
in {
  module-asusd-quiet = pkgs.runCommand "smartcool-module-asusd-quiet" {} ''
    test "${quietCfg.systemd.services.smartcool-asusd-quiet.serviceConfig.Type}" = notify
    test "${quietCfg.systemd.services.smartcool-asusd-quiet.serviceConfig.WatchdogSec}" = 30s
    test "${toString (builtins.elem "smartcool-asusd.service" quietCfg.systemd.services.smartcool-asusd-quiet.partOf)}" = 1
    case ${nixpkgs.lib.escapeShellArg quietCfg.systemd.services.smartcool-asusd-quiet-sleep.serviceConfig.ExecStop} in
      *"/bin/systemctl try-restart smartcool-asusd-quiet.service") ;;
      *) exit 1 ;;
    esac
    ${package}/bin/sc acoustic validate-policy --config ${quietCfg.environment.etc."smartcool/quiet.pkl".source}
    touch "$out"
  '';
  module-daemon =
    pkgs.runCommand "smartcool-module-daemon" {
      nativeBuildInputs = [
        pklx
        pkgs.cacert
      ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    } ''
      test "${basicCfg.systemd.services.smartcool.serviceConfig.Type}" = notify
      test "${basicCfg.systemd.services.smartcool.serviceConfig.NotifyAccess}" = main
      test "${toString (builtins.elem "thinkfan.service" basicCfg.systemd.services.smartcool.conflicts)}" = 1
      test "${toString (builtins.elem "sleep.target" basicCfg.systemd.services.smartcool-sleep.wantedBy)}" = 1
      test "${toString (builtins.elem "sleep.target" basicCfg.systemd.services.smartcool-wakeup.wantedBy)}" = 1
      test "${toString hasConflictAssertion}" = 1
      case ${nixpkgs.lib.escapeShellArg basicCfg.systemd.services.smartcool.serviceConfig.ExecStart} in
        *"/bin/sc daemon -c /etc/smartcool/config.pkl"*) ;;
        *) exit 1 ;;
      esac
      pklx eval ${dg2ConfigFile} > "$TMPDIR/dg2.nix"
      grep -F 'pci_bdf = "0000:0b:00.0"' "$TMPDIR/dg2.nix"
      grep -F 'qualification_path = "${dg2Board}"' "$TMPDIR/dg2.nix"
      grep -F 'temp_c = 85' "$TMPDIR/dg2.nix"
      grep -F 'percent = 100' "$TMPDIR/dg2.nix"
      grep -F 'restore_stock_on_stop = true' "$TMPDIR/dg2.nix"
      ${package}/bin/sc intel-dg2 validate --offline --config ${dg2ConfigFile}
      pklx eval ${basicCfg.environment.etc."smartcool/config.pkl".source} > "$TMPDIR/config.nix"
      grep -F 'poll_interval_ms = 2000' "$TMPDIR/config.nix"
      ${package}/bin/sc config --validate ${basicCfg.environment.etc."smartcool/config.pkl".source}
      touch $out
    '';

  module-quiet-daemon =
    pkgs.runCommand "smartcool-module-quiet-daemon" {
      nativeBuildInputs = [
        pklx
        pkgs.cacert
      ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    } ''
      pklx eval ${quietDaemonCfg.environment.etc."smartcool/config.pkl".source} > "$TMPDIR/quiet-config.nix"
      grep -F 'enabled = false' "$TMPDIR/quiet-config.nix"
      grep -F 'smoothing_tau_s = 15' "$TMPDIR/quiet-config.nix"
      grep -F 'emergency_temp_c = 95.5' "$TMPDIR/quiet-config.nix"
      grep -F 'spin_up_dwell_s = 25' "$TMPDIR/quiet-config.nix"
      grep -F 'min_running_pwm = 30' "$TMPDIR/quiet-config.nix"
      ${package}/bin/sc config --validate ${quietDaemonCfg.environment.etc."smartcool/config.pkl".source}
      touch $out
    '';

  module-nvidia =
    pkgs.runCommand "smartcool-module-nvidia" {
      nativeBuildInputs = [
        pklx
        pkgs.cacert
      ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    } ''
      test ${nixpkgs.lib.escapeShellArg nvidiaCfg.systemd.services.smartcool.environment.LD_LIBRARY_PATH} = ${nixpkgs.lib.escapeShellArg "${nvidiaCfg.hardware.nvidia.package}/lib"}
      test "${toString (builtins.elem "nvidia-persistenced.service" nvidiaCfg.systemd.services.smartcool.after)}" = 1
      test "${toString (builtins.elem "nvidia-persistenced.service" nvidiaCfg.systemd.services.smartcool.wants)}" = 1
      test -z "${toString (builtins.elem "nvidia-persistenced.service" (nvidiaCfg.systemd.services.smartcool.requires or []))}"
      ${package}/bin/sc config --validate ${nvidiaCfg.environment.etc."smartcool/config.pkl".source} | grep -F '1 nvidia devices'
      touch $out
    '';

  module-asusd =
    pkgs.runCommand "smartcool-module-asusd" {
      nativeBuildInputs = [
        pklx
        pkgs.cacert
      ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    } ''
      test "${toString (builtins.elem package asusdCfg.environment.systemPackages)}" = 1
      test "${toString (builtins.elem package basicCfg.environment.systemPackages)}" = 1
      test "${
        if asusdCfg.systemd.services ? smartcool
        then "1"
        else "0"
      }" = 0
      test "${asusdCfg.systemd.services.smartcool-asusd.serviceConfig.Type}" = oneshot
      test "${toString asusdCfg.systemd.services.smartcool-asusd.serviceConfig.RemainAfterExit}" = 1
      test "${toString (builtins.elem "asusd.service" asusdCfg.systemd.services.smartcool-asusd.after)}" = 1
      test "${toString (builtins.elem "asusd.service" asusdCfg.systemd.services.smartcool-asusd.requires)}" = 1
      test "${toString (builtins.elem "asusd.service" asusdCfg.systemd.services.smartcool-asusd.partOf)}" = 1
      test "${toString (builtins.elem asusdCfg.environment.etc."smartcool/asusd.pkl".source asusdCfg.systemd.services.smartcool-asusd.restartTriggers)}" = 1
      test ${nixpkgs.lib.escapeShellArg asusdCfg.systemd.services.smartcool-asusd.serviceConfig.ExecStart} = ${nixpkgs.lib.escapeShellArg "${package}/bin/sc asusd apply --config /etc/smartcool/asusd.pkl --apply"}
      pklx eval ${asusdCfg.environment.etc."smartcool/asusd.pkl".source} > "$TMPDIR/asusd.nix"
      grep -F 'name = "balanced"' "$TMPDIR/asusd.nix"
      grep -F 'fan = "GPU"' "$TMPDIR/asusd.nix"
      grep -F 'pwm = [' "$TMPDIR/asusd.nix"
      touch $out
    '';

  module-asusd-assertions =
    assert hasFailedAssertion missingAsusdSystem "services.smartcool.asusd requires services.asusd.enable";
    assert hasFailedAssertion emptyProfilesSystem "services.smartcool.asusd.profiles must not be empty";
    assert hasFailedAssertion unknownProfileSystem "services.smartcool.asusd.profiles contains an unknown profile name";
    assert hasFailedAssertion invalidCurveSystem "services.smartcool.asusd profiles require at least one unique fan and exactly 8 non-decreasing temp/PWM values";
    assert hasFailedAssertion decreasingCurveSystem "services.smartcool.asusd profiles require at least one unique fan and exactly 8 non-decreasing temp/PWM values";
      pkgs.runCommand "smartcool-module-asusd-assertions" {} ''
        touch $out
      '';
}
