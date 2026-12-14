package xkykmovie

import (
	"fmt"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"time"

	"pansou/model"
	"pansou/plugin"
	"pansou/util"
	"pansou/util/json"
)

const (
	defaultAPIBase = "https://xkykmovie.com/api/maccms"
	siteBase       = "https://xkykmovie.com"
)

var (
	quarkLinkRe = regexp.MustCompile(`https?://pan\.quark\.cn/s/[0-9a-zA-Z]+`)
	ucLinkRe    = regexp.MustCompile(`https?://drive\.uc\.cn/s/[0-9a-zA-Z]+`)

	driveMatchers = []struct {
		driveType string
		pattern   *regexp.Regexp
	}{
		{driveType: "quark", pattern: quarkLinkRe},
		{driveType: "uc", pattern: ucLinkRe},
	}
)

func init() {
	plugin.RegisterGlobalPlugin(NewXkykMoviePlugin())
}

// XkykMoviePlugin 星光影库网盘搜索插件，直连公开 MacCMS JSON 接口获取每日探测有效的夸克/UC资源。
type XkykMoviePlugin struct {
	*plugin.BaseAsyncPlugin
	apiBase string
}

// NewXkykMoviePlugin 创建星光影库异步插件实例。
func NewXkykMoviePlugin() *XkykMoviePlugin {
	return &XkykMoviePlugin{
		BaseAsyncPlugin: plugin.NewBaseAsyncPlugin("xkykmovie", 2),
		apiBase:         defaultAPIBase,
	}
}

// Search 执行搜索并返回结果列表。
func (p *XkykMoviePlugin) Search(keyword string, ext map[string]interface{}) ([]model.SearchResult, error) {
	result, err := p.SearchWithResult(keyword, ext)
	if err != nil {
		return nil, err
	}
	return result.Results, nil
}

// SearchWithResult 执行异步搜索并返回标准结果。
func (p *XkykMoviePlugin) SearchWithResult(keyword string, ext map[string]interface{}) (model.PluginSearchResult, error) {
	return p.AsyncSearchWithResult(keyword, p.doSearch, p.MainCacheKey, ext)
}

type maccmsResp struct {
	Code int          `json:"code"`
	Msg  string       `json:"msg"`
	List []maccmsItem `json:"list"`
}

type maccmsItem struct {
	VodID       string `json:"vod_id"`
	VodName     string `json:"vod_name"`
	TypeName    string `json:"type_name"`
	VodTime     string `json:"vod_time"`
	VodRemarks  string `json:"vod_remarks"`
	VodPlayFrom string `json:"vod_play_from"`
	VodPlayURL  string `json:"vod_play_url"`
	VodPic      string `json:"vod_pic"`
	VodActor    string `json:"vod_actor"`
	VodContent  string `json:"vod_content"`
	VodYear     string `json:"vod_year"`
	VodArea     string `json:"vod_area"`
	VodScore    string `json:"vod_score"`
}

func (p *XkykMoviePlugin) doSearch(client *http.Client, keyword string, ext map[string]interface{}) ([]model.SearchResult, error) {
	kw := strings.TrimSpace(keyword)
	if kw == "" {
		return nil, nil
	}

	searchURL := fmt.Sprintf("%s?ac=detail&wd=%s", strings.TrimRight(p.apiBase, "/"), url.QueryEscape(kw))
	req, err := http.NewRequest(http.MethodGet, searchURL, nil)
	if err != nil {
		return nil, fmt.Errorf("[xkykmovie] create request failed: %w", err)
	}
	req.Header.Set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36")
	req.Header.Set("Accept", "application/json, text/plain, */*")
	req.Header.Set("Accept-Language", "zh-CN,zh;q=0.9")
	req.Header.Set("Referer", siteBase+"/")

	resp, err := client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("[xkykmovie] request failed: %w", err)
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("[xkykmovie] HTTP %d", resp.StatusCode)
	}

	bodyBytes, err := util.ReadAllLimited(resp.Body, util.MaxUpstreamResponseBytes)
	if err != nil {
		return nil, fmt.Errorf("[xkykmovie] read response failed: %w", err)
	}

	var ar maccmsResp
	if err := json.Unmarshal(bodyBytes, &ar); err != nil {
		return nil, fmt.Errorf("[xkykmovie] decode response failed: %w", err)
	}
	if ar.Code != 1 {
		return nil, fmt.Errorf("[xkykmovie] API error (code=%d): %s", ar.Code, ar.Msg)
	}

	results := make([]model.SearchResult, 0, len(ar.List))
	for _, item := range ar.List {
		workTitle := strings.TrimSpace(item.VodName)
		dt := parseVodTime(item.VodTime)
		links := extractDriveLinks(item.VodPlayURL, workTitle, dt)
		if len(links) == 0 {
			continue
		}

		title := workTitle
		remarks := strings.TrimSpace(item.VodRemarks)
		if remarks != "" && !strings.Contains(title, remarks) {
			if title != "" {
				title = fmt.Sprintf("%s [%s]", title, remarks)
			} else {
				title = remarks
			}
		}

		vodID := strings.TrimSpace(item.VodID)
		uniqueID := "xkykmovie-" + vodID
		if vodID == "" {
			uniqueID = "xkykmovie-" + links[0].URL
		}

		var tags []string
		if cat := strings.TrimSpace(item.TypeName); cat != "" {
			tags = []string{cat}
		}

		var images []string
		if pic := strings.TrimSpace(item.VodPic); strings.HasPrefix(pic, "http") {
			images = []string{pic}
		}

		results = append(results, model.SearchResult{
			UniqueID: uniqueID,
			Title:    title,
			Content:  buildContent(item, vodID),
			Datetime: dt,
			Links:    links,
			Tags:     tags,
			Images:   images,
			Channel:  "",
		})
	}

	return results, nil
}

func extractDriveLinks(playURL, workTitle string, dt time.Time) []model.Link {
	if strings.TrimSpace(playURL) == "" {
		return nil
	}
	seen := make(map[string]struct{})
	var links []model.Link

	for _, matcher := range driveMatchers {
		matches := matcher.pattern.FindAllString(playURL, -1)
		for _, raw := range matches {
			clean := strings.Replace(raw, "http://", "https://", 1)
			if _, exists := seen[clean]; exists {
				continue
			}
			seen[clean] = struct{}{}
			links = append(links, model.Link{
				Type:      matcher.driveType,
				URL:       clean,
				Password:  "",
				Datetime:  dt,
				WorkTitle: workTitle,
			})
		}
	}

	return links
}

func parseVodTime(raw string) time.Time {
	s := strings.TrimSpace(raw)
	if s != "" {
		if t, err := time.Parse("2006-01-02 15:04:05", s); err == nil {
			return t
		}
	}
	return time.Now().UTC()
}

func buildContent(item maccmsItem, vodID string) string {
	var parts []string

	var meta []string
	if cat := strings.TrimSpace(item.TypeName); cat != "" {
		meta = append(meta, cat)
	}
	if year := strings.TrimSpace(item.VodYear); year != "" {
		meta = append(meta, year)
	}
	if area := strings.TrimSpace(item.VodArea); area != "" {
		meta = append(meta, area)
	}
	if score := strings.TrimSpace(item.VodScore); score != "" && score != "0.0" && score != "0" {
		meta = append(meta, "评分 "+score)
	}
	if len(meta) > 0 {
		parts = append(parts, strings.Join(meta, " | "))
	}

	if actor := strings.TrimSpace(item.VodActor); actor != "" {
		parts = append(parts, actor)
	}
	if intro := strings.TrimSpace(item.VodContent); intro != "" {
		parts = append(parts, truncateRunes(intro, 200))
	}
	if vodID != "" {
		parts = append(parts, fmt.Sprintf("详情: %s/movie/%s", siteBase, url.PathEscape(vodID)))
	}

	return strings.Join(parts, "\n")
}

func truncateRunes(s string, max int) string {
	if max <= 0 {
		return ""
	}
	runes := []rune(s)
	if len(runes) <= max {
		return s
	}
	return string(runes[:max]) + "..."
}
