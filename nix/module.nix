{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.smartcool;
  # nvidia may arrive through the option or through raw settings.
  useNvidia = cfg.nvidia != [] || (cfg.settings.nvidia or []) != [];
  asusdCfg = cfg.asusd;
  dg2 = cfg.intelDg2.settings;

  pklString = value: "\"${builtins.replaceStrings ["\\" "\"" "\n" "\r" "\t"] ["\\\\" "\\\"" "\\n" "\\r" "\\t"] value}\"";

  pklKey = key:
    if builtins.match "[A-Za-z_][A-Za-z0-9_]*" key != null
    then key
    else throw "services.smartcool.settings contains unsupported Pkl key ${key}";

  pklValue = value:
    if value == null
    then "null"
    else if builtins.isBool value
    then
      if value
      then "true"
      else "false"
    else if builtins.isInt value
    then toString value
    else if builtins.isFloat value
    then let
      text = toString value;
    in
      if builtins.match ".*[.eE].*" text != null
      then text
      else "${text}.0"
    else if builtins.isString value
    then pklString value
    else if builtins.isList value
    then
      if value == []
      then "new Listing {}"
      else ''
        new Listing {
        ${lib.concatMapStringsSep "\n" (item: "  ${pklValue item}") value}
        }
      ''
    else if builtins.isAttrs value
    then
      if value == {}
      then "new {}"
      else ''
        new {
        ${lib.concatStringsSep "\n" (lib.mapAttrsToList (name: item: "  ${pklKey name} = ${pklValue item}") value)}
        }
      ''
    else throw "services.smartcool.settings contains unsupported value type ${builtins.typeOf value}";

  pklModule = value:
    if builtins.isAttrs value
    then lib.concatStringsSep "\n" (lib.mapAttrsToList (name: item: "${pklKey name} = ${pklValue item}") value)
    else throw "services.smartcool.settings must be an attribute set";

  asusdCurveType = lib.types.submodule {
    options = {
      fan = lib.mkOption {
        type = lib.types.enum ["CPU" "GPU" "MID"];
        description = "asusd firmware fan identifier.";
      };
      temp = lib.mkOption {
        type = lib.types.listOf (lib.types.ints.between 0 100);
        description = "Eight non-decreasing firmware curve temperatures in degrees Celsius.";
      };
      pwm = lib.mkOption {
        type = lib.types.listOf (lib.types.ints.between 0 255);
        description = "Eight non-decreasing raw firmware PWM values in the 0..255 range.";
      };
      enabled = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Whether asusd should activate this firmware curve.";
      };
    };
  };

  nonDecreasing = values:
    lib.all lib.id (lib.zipListsWith (left: right: left <= right) values (lib.drop 1 values));
  dg2Endpoint = lib.last dg2.curve;

  profileValid = curves: let
    fans = map (curve: curve.fan) curves;
  in
    curves
    != []
    && builtins.length fans
    == builtins.length (lib.unique fans)
    && lib.all (
      curve:
        builtins.length curve.temp
        == 8
        && builtins.length curve.pwm == 8
        && nonDecreasing curve.temp
        && nonDecreasing curve.pwm
    )
    curves;
  knownProfiles = ["balanced" "performance" "quiet" "low_power" "custom"];
  asusdCurve = curve: ''
    new FanCurve {
      fan = ${pklString curve.fan}
      temp = ${pklValue curve.temp}
      pwm = ${pklValue curve.pwm}
      enabled = ${pklValue curve.enabled}
    }
  '';
  asusdProfile = name: curves: ''
    new Profile {
      name = ${pklString name}
      curves = new Listing {
        ${lib.concatMapStringsSep "\n" asusdCurve curves}
      }
    }
  '';
  asusdPkl = ''
    amends "${../pkl/AsusdConfig.pkl}"

    profiles = new Listing {
      ${lib.concatStringsSep "\n" (lib.mapAttrsToList asusdProfile asusdCfg.profiles)}
    }

    laptop_fan_stop_c = new Mapping {
      ${lib.concatStringsSep "\n" (lib.mapAttrsToList (fan: temp: "[${pklString fan}] = ${toString temp}") asusdCfg.laptopMode.fanStopTemp)}
    }
  '';
in {
  options.services.smartcool = {
    enable = lib.mkEnableOption "SmartCool fan control daemon";

    package = lib.mkPackageOption pkgs "smartcool" {};

    settings = lib.mkOption {
      type = lib.types.attrs;
      default = {};
      description = "SmartCool configuration serialized to Pkl.";
    };

    nvidia = lib.mkOption {
      type = lib.types.listOf lib.types.attrs;
      default = [];
      description = ''
        NVIDIA GPUs whose fans are driven through NVML. Each entry has `device`
        (PCI bus id or index), optional `hysteresis`, and `fans`, a list of
        `{ index; disabled ? false; curve = [{ temp; percent; }]; }`. The driver
        library comes from `hardware.nvidia.package`.
      '';
    };

    intelDg2 = {
      enable = lib.mkEnableOption "independent supervision of a board-qualified i915 DG2 fan table";
      settings.pci_bdf = lib.mkOption {
        type = lib.types.strMatching "[[:xdigit:]]{4}:[[:xdigit:]]{2}:[01][[:xdigit:]]\\.[0-7]";
        example = "0000:0b:00.0";
        description = "Zero-padded PCI address of the qualified DG2 device.";
      };
      settings.qualification_path = lib.mkOption {
        type = lib.types.path;
        apply = path: "${path}";
        description = "Path to the board qualification JSON required for supervision.";
      };
      settings.curve = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule {
          options = {
            temp_c = lib.mkOption {
              type = lib.types.ints.between 0 120;
              description = "Temperature in whole degrees Celsius.";
            };
            percent = lib.mkOption {
              type = lib.types.ints.between 0 100;
              description = "Fan speed request in percent, subject to the qualified minimum.";
            };
          };
        });
        description = "One to nine qualified points ending at 100% by 85 °C.";
      };
      settings.poll_interval_ms = lib.mkOption {
        type = lib.types.ints.between 500 10000;
        description = "Milliseconds between telemetry samples.";
      };
      settings.overheat_temp_c = lib.mkOption {
        type = lib.types.ints.between 1 95;
        description = "Temperature in degrees Celsius at which to request stock cooling. Must not be below the final curve point.";
      };
      settings.stall_debounce_secs = lib.mkOption {
        type = lib.types.addCheck lib.types.int (seconds: seconds >= 5);
        description = "Continuous low-RPM seconds after settling before requesting stock cooling (at least 5).";
      };
      settings.restore_stock_on_stop = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Request stock cooling on orderly stop. Emergency fallback is unconditional.";
      };
    };

    asusd = {
      enable = lib.mkEnableOption "declarative asusd firmware fan curves";

      quietControl = {
        enable = lib.mkEnableOption "acoustically qualified ASUS cooling/power supervision";
        settings = lib.mkOption {
          type = lib.types.attrs;
          default = {};
          description = "Qualified host-specific quiet envelopes serialized to QuietPolicy.pkl. The supervisor owns GPU locked clocks while active.";
        };
      };

      laptopMode.fanStopTemp = lib.mkOption {
        type = lib.types.attrsOf (lib.types.ints.between 0 100);
        default = {};
        example = {
          CPU = 65;
          GPU = 60;
        };
        description = ''
          Laptop mode, for fan longevity: per-fan temperature in degrees Celsius
          through which every profile requests a stopped fan. Curve points at or
          below it are rewritten to zero PWM; the final point is never rewritten.
          Calibrate per machine: a stopped fan trades chassis and battery heat
          for fewer running hours.
        '';
      };

      profiles = lib.mkOption {
        type = lib.types.attrsOf (lib.types.listOf asusdCurveType);
        default = {};
        description = "asusd firmware fan curves keyed by platform profile.";
        example = lib.literalExpression ''
          {
            balanced = [
              {
                fan = "CPU";
                temp = [30 40 50 60 70 80 90 100];
                pwm = [0 10 30 60 100 150 210 255];
              }
            ];
          }
        '';
      };
    };
  };

  config = lib.mkMerge [
    (lib.mkIf cfg.intelDg2.enable {
      assertions = [
        {
          assertion = dg2.curve != [] && builtins.length dg2.curve <= 9;
          message = "services.smartcool.intelDg2.settings.curve requires 1 to 9 points";
        }
        {
          assertion = lib.all lib.id (lib.zipListsWith (a: b: a.temp_c < b.temp_c) dg2.curve (lib.drop 1 dg2.curve));
          message = "services.smartcool.intelDg2.settings.curve requires strictly increasing temp_c";
        }
        {
          assertion = nonDecreasing (map (point: point.percent) dg2.curve);
          message = "services.smartcool.intelDg2.settings.curve requires nondecreasing percent";
        }
        {
          assertion = dg2.curve != [] && dg2Endpoint.percent == 100 && dg2Endpoint.temp_c <= 85;
          message = "services.smartcool.intelDg2.settings.curve must end at 100% by 85 °C";
        }
        {
          assertion = dg2.curve == [] || dg2.overheat_temp_c >= dg2Endpoint.temp_c;
          message = "services.smartcool.intelDg2.settings.overheat_temp_c must not be below the curve endpoint";
        }
      ];

      environment.systemPackages = [cfg.package];
      environment.etc."smartcool/intel-dg2.pkl".text = pklModule dg2 + "\n";
      systemd.services.smartcool-intel-dg2 = {
        description = "Supervise the qualified i915 DG2 fan table";
        wantedBy = ["multi-user.target"];
        restartTriggers = [config.environment.etc."smartcool/intel-dg2.pkl".source];
        serviceConfig = {
          Type = "notify";
          NotifyAccess = "main";
          ExecStart = "${cfg.package}/bin/sc intel-dg2 supervise --config /etc/smartcool/intel-dg2.pkl";
          Restart = "on-failure";
          RestartSec = "2s";
          WatchdogSec = "30s";
          TimeoutStopSec = "20s";
          RuntimeDirectory = "smartcool";
          StateDirectory = "smartcool";
          RuntimeDirectoryPreserve = "yes";

          # dg2_fan_table is root-owned 0200. Keep hwmon sysfs writable.
          User = "root";
          CapabilityBoundingSet = "";
          NoNewPrivileges = true;
          PrivateNetwork = true;
          ProtectHome = true;
          ProtectKernelModules = true;
          ProtectKernelLogs = true;
          RestrictSUIDSGID = true;
        };
      };

      systemd.services.smartcool-intel-dg2-sleep = {
        description = "Revalidate an active SmartCool DG2 supervisor after sleep";
        wantedBy = ["sleep.target"];
        before = ["sleep.target"];
        unitConfig = {
          DefaultDependencies = false;
          StopWhenUnneeded = true;
        };
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = "${pkgs.coreutils}/bin/true";
          ExecStop = "${pkgs.systemd}/bin/systemctl try-restart --no-block smartcool-intel-dg2.service";
        };
      };
    })

    (lib.mkIf asusdCfg.quietControl.enable {
      assertions = [
        {
          assertion = asusdCfg.enable && !cfg.enable;
          message = "ASUS quiet supervision requires firmware curves and cannot share fans with the manual hwmon daemon";
        }
      ];
      environment.etc."smartcool/quiet.pkl".text = ''
        amends "${../pkl/QuietPolicy.pkl}"
        ${pklModule asusdCfg.quietControl.settings}
      '';
      systemd.tmpfiles.rules = ["d /run/smartcool 0755 root root -"];
      systemd.services.smartcool-asusd-quiet = {
        description = "Enforce SmartCool's qualified ASUS acoustic envelope";
        wantedBy = ["multi-user.target"];
        after = ["asusd.service" "smartcool-asusd.service"];
        requires = ["asusd.service" "smartcool-asusd.service"];
        partOf = ["asusd.service" "smartcool-asusd.service"];
        restartTriggers = [config.environment.etc."smartcool/quiet.pkl".source];
        path = [config.hardware.nvidia.package pkgs.coreutils];
        serviceConfig = {
          Type = "notify";
          NotifyAccess = "main";
          WatchdogSec = "30s";
          TimeoutStartSec = "30s";
          ExecStart = "${cfg.package}/bin/sc asusd supervise --config /etc/smartcool/quiet.pkl";
          Restart = "on-failure";
          RestartSec = "5s";
          TimeoutStopSec = "60s";
          KillMode = "control-group";
        };
      };
      # Respect an intentionally stopped supervisor, but reapply GPU clock
      # requests after drivers suspend/reset. No extra shell policy engine.
      systemd.services.smartcool-asusd-quiet-sleep = {
        wantedBy = ["sleep.target"];
        before = ["sleep.target"];
        unitConfig.StopWhenUnneeded = true;
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = "${pkgs.coreutils}/bin/true";
          ExecStop = "${config.systemd.package}/bin/systemctl try-restart smartcool-asusd-quiet.service";
          TimeoutStopSec = "90s";
        };
      };
    })
    (lib.mkIf (cfg.enable || asusdCfg.enable) {
      environment.systemPackages = [cfg.package];
    })

    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = !config.services.thinkfan.enable;
          message = "services.smartcool and services.thinkfan cannot be enabled together";
        }
      ];

      environment.etc."smartcool/config.pkl".text = pklModule (cfg.settings // lib.optionalAttrs (cfg.nvidia != []) {inherit (cfg) nvidia;}) + "\n";

      systemd.services = {
        smartcool = {
          description = "SmartCool fan control daemon";
          wantedBy = ["multi-user.target"];
          after = ["local-fs.target"] ++ lib.optional useNvidia "nvidia-persistenced.service";
          wants = lib.optional useNvidia "nvidia-persistenced.service";
          # NVML dlopens libnvidia-ml.so.1; take it from the system driver package.
          environment = lib.mkIf useNvidia {
            LD_LIBRARY_PATH = "${config.hardware.nvidia.package}/lib";
          };
          conflicts = ["thinkfan.service"];
          serviceConfig = {
            Type = "notify";
            NotifyAccess = "main";
            ExecStart = "${cfg.package}/bin/sc daemon -c /etc/smartcool/config.pkl";
            Restart = "on-failure";
            RestartSec = "1s";
            RuntimeDirectory = "smartcool";
            # Stopping the manual daemon must not unlink a live DG2 writer lock.
            RuntimeDirectoryPreserve = lib.mkIf cfg.intelDg2.enable "yes";
            PrivateNetwork = true;
            WatchdogSec = "${toString (lib.max 10000 ((cfg.settings.poll_interval_ms or 2000) * 3))}ms";
          };
        };

        smartcool-sleep = {
          description = "Release SmartCool fan control before sleep";
          wantedBy = ["sleep.target"];
          before = ["sleep.target"];
          serviceConfig.Type = "oneshot";
          script = "${config.systemd.package}/bin/systemctl stop smartcool.service";
        };

        smartcool-wakeup = {
          description = "Restart SmartCool fan control after waking";
          wantedBy = ["sleep.target"];
          after = [
            "suspend.target"
            "suspend-then-hibernate.target"
            "hybrid-sleep.target"
            "hibernate.target"
          ];
          serviceConfig.Type = "oneshot";
          script = "${config.systemd.package}/bin/systemctl start smartcool.service";
        };
      };
    })

    (lib.mkIf asusdCfg.enable {
      assertions = [
        {
          assertion = config.services.asusd.enable;
          message = "services.smartcool.asusd requires services.asusd.enable";
        }
        {
          assertion = asusdCfg.profiles != {};
          message = "services.smartcool.asusd.profiles must not be empty";
        }
        {
          assertion = lib.all (name: builtins.elem name knownProfiles) (builtins.attrNames asusdCfg.profiles);
          message = "services.smartcool.asusd.profiles contains an unknown profile name";
        }
        {
          assertion = lib.all profileValid (builtins.attrValues asusdCfg.profiles);
          message = "services.smartcool.asusd profiles require at least one unique fan and exactly 8 non-decreasing temp/PWM values";
        }
      ];

      environment.etc."smartcool/asusd.pkl".text = asusdPkl;

      systemd.services.smartcool-asusd = {
        description = "Apply SmartCool asusd firmware fan curves";
        wantedBy = ["multi-user.target"];
        after = ["asusd.service"];
        requires = ["asusd.service"];
        partOf = ["asusd.service"];
        restartTriggers = [config.environment.etc."smartcool/asusd.pkl".source];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = "${cfg.package}/bin/sc asusd apply --config /etc/smartcool/asusd.pkl --apply";
        };
      };
    })
  ];
}
