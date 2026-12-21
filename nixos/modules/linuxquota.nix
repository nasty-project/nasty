# Kent Overstreet's linuxquota fork with bcachefs project quota support.
#
# The mainline quota-tools (4.11) do not recognise bcachefs as a quota-capable
# filesystem. This fork adds:
#   - bcachefs detection via quotactl_fd() on the mountpoint: bcachefs >= 1.40
#     superblocks have no block device for the device-path quotactl to find
#   - setproject: sets project IDs on directories via FS_IOC_FSSETXATTR +
#     BCHFS_IOC_REINHERIT_ATTRS for efficient bcachefs-native inheritance
#   - setquota -P / repquota -P: project quota limit management
#
# Source: http://evilpiepirate.org/git/linuxquota.git
# Used by NASty to enforce per-subvolume size limits via bcachefs project quotas.

{ pkgs, ... }:

let
  linuxquota = pkgs.stdenv.mkDerivation {
    pname = "linuxquota";
    version = "4.11-bcachefs";

    src = pkgs.fetchgit {
      url = "http://evilpiepirate.org/git/linuxquota.git";
      rev = "de493637fdfa72fdaa29cb29df65ff559d602051";
      hash = "sha256-4IUC6a8e2ENF+pURH1elRJhXvHdCniF3j8ZvLgrPrXg=";
    };

    nativeBuildInputs = with pkgs; [
      autoconf
      automake
      gettext
      libtool
      pkg-config
    ];

    # ext2direct support requires e2fsprogs dev headers; disable it to keep
    # the build simple — NASty only uses bcachefs.
    configureFlags = [
      "--disable-ldap"
      "--disable-ext2direct"
    ];

    preConfigure = ''
      ./autogen.sh
    '';

    meta = {
      description = "Linux quota tools with bcachefs project quota support";
      homepage = "http://evilpiepirate.org/git/linuxquota.git";
      license = pkgs.lib.licenses.gpl2Only;
      platforms = pkgs.lib.platforms.linux;
    };
  };

in {
  options.nasty.linuxquota = pkgs.lib.mkOption {
    type = pkgs.lib.types.package;
    default = linuxquota;
    readOnly = true;
    description = "linuxquota package with bcachefs support";
  };

  config = {
    environment.systemPackages = [ linuxquota ];
  };
}
