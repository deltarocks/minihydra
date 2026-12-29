{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.minihydra-shell;
in
{
  options.programs.minihydra-shell = {
    enable = lib.mkEnableOption "minihydra-shell, which loads approved flake dev shells into fish";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.minihydra-shell;
      defaultText = lib.literalExpression "minihydra.packages.\${system}.minihydra-shell";
      description = "The minihydra-shell package to use.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    programs.fish.interactiveShellInit = ''
      ${lib.getExe cfg.package} hook fish | source
    '';

    systemd.user.services.minihydra-shell = {
      description = "Evaluates flake dev shells in the background";
      wantedBy = [ "default.target" ];
      path = [
        pkgs.gitMinimal
        pkgs.openssh
      ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} daemon";
        Restart = "on-failure";
      };
    };
  };
}
