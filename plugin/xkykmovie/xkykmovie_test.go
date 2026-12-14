package xkykmovie

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestDoSearchQuarkAndUC(t *testing.T) {
	var requestedWD string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("ac") != "detail" {
			t.Fatalf("expected ac=detail, got %q", r.URL.Query().Get("ac"))
		}
		requestedWD = r.URL.Query().Get("wd")
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{
			"code": 1,
			"msg": "数据列表",
			"list": [
				{
					"vod_id": "uuid-1",
					"vod_name": "肖申克的救赎",
					"type_name": "电影",
					"vod_time": "2026-10-29 09:08:51",
					"vod_remarks": "1994 / 4K超清",
					"vod_play_from": "夸克$$$UC",
					"vod_play_url": "正片$push://https://pan.quark.cn/s/abc123456789#备用$push://http://pan.quark.cn/s/abc123456789$$$正片$push://https://drive.uc.cn/s/def987654321",
					"vod_pic": "https://wsrv.nl/?url=https%3A%2F%2Fimage.tmdb.org%2Ft%2Fp%2Fw500%2Ftest.jpg",
					"vod_actor": "蒂姆·罗宾斯 / 摩根·弗里曼",
					"vod_content": "一部关于希望与自由的经典电影。",
					"vod_year": "1994",
					"vod_area": "美国",
					"vod_score": "9.7"
				},
				{
					"vod_id": "uuid-m3u8-only",
					"vod_name": "仅在线流测试",
					"type_name": "电影",
					"vod_time": "2026-10-30 12:00:00",
					"vod_play_from": "极速秒播",
					"vod_play_url": "正片$https://example.com/index.m3u8"
				}
			]
		}`))
	}))
	defer srv.Close()

	p := NewXkykMoviePlugin()
	p.apiBase = srv.URL

	results, err := p.doSearch(srv.Client(), " 肖申克 ", nil)
	if err != nil {
		t.Fatalf("doSearch failed: %v", err)
	}
	if requestedWD != "肖申克" {
		t.Fatalf("expected trimmed wd '肖申克', got %q", requestedWD)
	}
	if len(results) != 1 {
		t.Fatalf("expected 1 result (m3u8-only item skipped), got %d", len(results))
	}

	res := results[0]
	if res.Channel != "" {
		t.Fatalf("expected empty Channel for plugin result, got %q", res.Channel)
	}
	if res.UniqueID != "xkykmovie-uuid-1" {
		t.Fatalf("unexpected UniqueID: %q", res.UniqueID)
	}
	if res.Title != "肖申克的救赎 [1994 / 4K超清]" {
		t.Fatalf("unexpected Title: %q", res.Title)
	}
	expectedTime := time.Date(2026, 10, 29, 9, 8, 51, 0, time.UTC)
	if !res.Datetime.Equal(expectedTime) {
		t.Fatalf("expected Datetime %v, got %v", expectedTime, res.Datetime)
	}
	if len(res.Links) != 2 {
		t.Fatalf("expected 2 deduplicated drive links (quark + uc), got %d: %+v", len(res.Links), res.Links)
	}
	if res.Links[0].Type != "quark" || res.Links[0].URL != "https://pan.quark.cn/s/abc123456789" {
		t.Fatalf("unexpected quark link: %+v", res.Links[0])
	}
	if res.Links[1].Type != "uc" || res.Links[1].URL != "https://drive.uc.cn/s/def987654321" {
		t.Fatalf("unexpected uc link: %+v", res.Links[1])
	}
	for _, l := range res.Links {
		if l.WorkTitle != "肖申克的救赎" {
			t.Fatalf("expected WorkTitle '肖申克的救赎', got %q", l.WorkTitle)
		}
	}
	if len(res.Tags) != 1 || res.Tags[0] != "电影" {
		t.Fatalf("unexpected Tags: %+v", res.Tags)
	}
	if len(res.Images) != 1 || !strings.HasPrefix(res.Images[0], "https://wsrv.nl/") {
		t.Fatalf("unexpected Images: %+v", res.Images)
	}
	if !strings.Contains(res.Content, "https://xkykmovie.com/movie/uuid-1") {
		t.Fatalf("expected detail URL in Content, got %q", res.Content)
	}
}

func TestDoSearchEmptyAndErrors(t *testing.T) {
	var calls atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := calls.Add(1)
		if n == 1 {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"code":0,"msg":"接口请求异常","list":[]}`))
	}))
	defer srv.Close()

	p := NewXkykMoviePlugin()
	p.apiBase = srv.URL

	res, err := p.doSearch(srv.Client(), "   ", nil)
	if err != nil || len(res) != 0 {
		t.Fatalf("expected nil result & nil error for blank keyword, got (%v, %v)", res, err)
	}
	if calls.Load() != 0 {
		t.Fatalf("expected 0 HTTP calls for blank keyword, got %d", calls.Load())
	}

	if _, err := p.doSearch(srv.Client(), "test", nil); err == nil {
		t.Fatal("expected error for HTTP 500")
	}

	if _, err := p.doSearch(srv.Client(), "test", nil); err == nil {
		t.Fatal("expected error for API code=0")
	}
}
