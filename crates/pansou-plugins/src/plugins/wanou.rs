use crate::common::movie_feed::MovieFeed;

// Both names share one upstream response per search. Wanou trusts the URL over the feed tag.
pub(super) static SOURCE: MovieFeed = MovieFeed {
    name: "wanou",
    priority: 1,
    target: super::ouge::SOURCE.target,
    kind: |_, detected| detected,
};
