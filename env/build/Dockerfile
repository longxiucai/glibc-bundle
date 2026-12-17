FROM ubuntu:24.04 AS builder

RUN echo 'APT::Sandbox::User "root";' > /etc/apt/apt.conf.d/99sandbox \
    && echo 'Acquire::Retries "5";' > /etc/apt/apt.conf.d/99retries

RUN apt-get update \
    && apt-get install -y --no-install-recommends cargo rustc musl-tools binutils \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace

FROM ubuntu:24.04 AS runtime

RUN echo 'APT::Sandbox::User "root";' > /etc/apt/apt.conf.d/99sandbox \
    && echo 'Acquire::Retries "5";' > /etc/apt/apt.conf.d/99retries \
    && apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev binutils \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace

FROM ubuntu:24.04 AS runtime-appimage

RUN echo 'APT::Sandbox::User "root";' > /etc/apt/apt.conf.d/99sandbox \
    && echo 'Acquire::Retries "5";' > /etc/apt/apt.conf.d/99retries \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
      gcc libc6-dev binutils \
      squashfs-tools \
      ca-certificates xdg-utils shared-mime-info desktop-file-utils \
      libgtk-3-0t64 libgdk-pixbuf-2.0-0 librsvg2-2 \
      libnss3 libgbm1 libasound2t64 libcups2t64 libdrm2 libegl1 libgl1 libvulkan1 \
      libxkbcommon0 libxkbcommon-x11-0 libx11-xcb1 libxcb1 libxrandr2 libxcursor1 \
      libxi6 libxcomposite1 libxdamage1 libxfixes3 libxrender1 libxtst6 libxss1 \
      libxcb-shape0 libxcb-randr0 libxcb-xinerama0 libxcb-cursor0 libxcb-icccm4 \
      libxcb-keysyms1 libxcb-image0 libxcb-render-util0 \
      libnotify4 libayatana-appindicator3-1 libatspi2.0-0t64 libsecret-1-0 \
      zenity dbus-x11 dconf-gsettings-backend gsettings-desktop-schemas \
      fonts-noto-cjk fonts-noto-color-emoji fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
