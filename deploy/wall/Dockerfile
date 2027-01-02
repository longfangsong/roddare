FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      cage sway chromium xwayland libcap2-bin python3 grim \
      libgl1-mesa-dri libegl1 libgbm1 \
      ca-certificates fonts-noto-cjk fonts-dejavu-core \
 && rm -rf /var/lib/apt/lists/*
COPY wall-start.sh wall-client.sh wall-browser-loop.sh wall-control.py /usr/local/bin/
COPY sway.conf /etc/wall/sway.conf
COPY policy.json /etc/chromium/policies/managed/wall.json
COPY 99-wall.conf /etc/fonts/conf.d/99-wall.conf
COPY fonts/ /usr/share/fonts/mac/
RUN fc-cache -f
RUN chmod +x /usr/local/bin/wall-start.sh /usr/local/bin/wall-client.sh \
      /usr/local/bin/wall-browser-loop.sh /usr/local/bin/wall-control.py
CMD ["/usr/local/bin/wall-start.sh"]
