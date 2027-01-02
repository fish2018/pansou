FROM rust:1.100-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tests/fixtures ./tests/fixtures
RUN cargo build --locked --release --bin pansou

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 -m 0700 /app/cache
WORKDIR /app
COPY --from=build /src/target/release/pansou /usr/local/bin/pansou
# Direct Docker runs may inherit a low soft limit even when the hard limit is high.
COPY --chmod=0755 <<'EOF' /usr/local/bin/pansou-entrypoint
#!/bin/sh
set -eu
soft=$(ulimit -Sn)
if [ "$soft" != unlimited ] && [ "$soft" -lt 65536 ]; then
    limit=$(ulimit -Hn)
    if [ "$limit" = unlimited ] || [ "$limit" -gt 65536 ]; then
        limit=65536
    fi
    ulimit -Sn "$limit"
    if [ "$limit" -lt 65536 ]; then
        echo "nofile hard limit is $limit, use --ulimit nofile=65536:65536 for high concurrency" >&2
    fi
fi
exec /usr/local/bin/pansou "$@"
EOF
ENV ENABLED_PLUGINS=5266ys,btbtlb,buerchen,clmao,clxiong,cyg,diduan,duanjuw,duoduo,dygang,dyyj,dyyjpro,erxiaopan,feikuai,gying,haitunsou,hdmoli,hjzhencai,huban,ikantv,jutoushe,kkv,labi,leso,lou1,meitizy,melost,muou,nyaa,ouge,qqpd,quark4k,quarkres,quarksoo,quarktv,sousou,susu,thepiratebay,u3c3,wanou,weibo,woniu,xb6v,xiaoban,xiaoyu,xiaozhang,xkykmovie,xuexizhinan,yunso,yunsou,zxzj
ENV CACHE_PATH=/app/cache \
    CHANNELS=tgsearchers7,Aliyun_4K_Movies,yunpanx,yp123pan,yunpanxunlei,tianyifc,peccxinpd,gotopan,PanjClub,baicaoZY,MCPH02,MCPH03,bdwpzhpd,Q66Share,ucwpzy,shareAliyun,Quark_Movies,XiangxiuNBB,ucquark,xx123pan,yingshifenxiang123,zyfb123,Lsp115,taoxgzy,Channel_Shares_115,vip115hot,wp123zy,yunpan139,yunpan189,yunpanuc,yydf_hzl,leoziyuan,yoyokuakeduanju,TG654TG,QukanMovie,yeqingjie_GJG666,movielover8888_film3,Baidu_netdisk,D_wusun,FLMdongtianfudi,KaiPanshare,rjyxfx,PikPak_Share_Channel,newproductsourcing,QuarkFree,yunpanNB,kkdj001,xxzlzn,pxyunpanxunlei,jxwpzy,kuakedongman,xiangnikanj,solidsexydoll,guoman4K,zdqxm,kduanju,cilidianying,CBduanju,SharePanFilms,dzsgx,BooksRealm,douerpan,Netdisk_Movies,yunpanquark,ciliziyuanku,jzmm_123pan,wpan8,mqte5,regengguangya,regeng115,regeng123,yy80986098,pan_guangya,guangyapan_episode,guangya_hdhive,guangyapindao,quark_res,domgmingapk,dianying4k,tgbokee,ucshare,gokuapan,WFYSFX03,gimy100,gimy115iso,fcij5,xvth5,xuexiziliaobaibaoku,phzvip,jdbigdiscount,youxigs,zhoulanziyuan,seedhub_pro,jnjy_5,xxziliao,wpzyk,ruanjianfenxiang77,jpnd5,XunLeiPinDao,a123fxme,WPpindao,kuyupan,djya5,zh_vip,gdsharing,guangyaya2026,alyp_17362,baidyunpan,yunpans,rbzhwpzy,Panzi88com \
    MALLOC_ARENA_MAX=4 \
    PANSOU_MEMORY_MIB=1152 \
    HTTP_LISTEN_BACKLOG=8192 \
    HTTP_MAX_CONNS=16384 \
    HTTP_IDLE_TIMEOUT=60 \
    UPSTREAM_IDLE_CONN_TIMEOUT_SECONDS=60 \
    HTTP_POOL_MIB=16 \
    HTTP_INFLIGHT_MIB=96 \
    HTTP_PARSER_MIB=48 \
    OUTBOUND_MAX_CONCURRENCY=160 \
    SEARCH_ADMISSION_MAX_WAITERS=128 \
    SEARCH_ADMISSION_WAIT_MS=150 \
    ASYNC_RESPONSE_TIMEOUT=4 \
    PLUGIN_TIMEOUT=6 \
    TG_CHANNEL_REQUEST_TIMEOUT_SECONDS=6 \
    CACHE_MAX_SIZE=512 \
    CACHE_L1_MIB=48 \
    CACHE_REDB_MIB=16 \
    CACHE_QUEUE_MIB=16 \
    CHECK_CACHE_MIB=12 \
    ENABLE_COMPRESSION=true
USER 10001:10001
EXPOSE 8888
HEALTHCHECK --interval=30s --timeout=10s --start-period=40s --retries=3 \
    CMD curl --noproxy '*' -fsS --max-time 5 -o /dev/null "http://127.0.0.1:${PORT:-8888}/api/health" || exit 1
ENTRYPOINT ["/usr/local/bin/pansou-entrypoint"]
