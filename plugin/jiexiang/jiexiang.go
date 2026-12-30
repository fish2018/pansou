// Package jiexiang 是一个从 JSON 资源清单搜索网盘分享链接的 PanSou 插件。
//
// 资源清单默认从公开 HTTPS 地址读取，也可以用 JIEXIANG_LIB_URL 换成自己的地址；
// 本地调试可设置 JIEXIANG_LIB_PATH（或兼容 MYLIB_PATH）读取 JSON 文件。
// 清单格式支持 {"resources":[{...}]} 或 [{...}]。
package jiexiang

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"

	"pansou/model"
	"pansou/plugin"
)

const pluginName = "jiexiang"

// 默认公开资源清单；可用 JIEXIANG_LIB_URL 覆盖。
const defaultLibURL = "https://raw.githubusercontent.com/haonanren118/jiexiang-pansou-data/main/my_resources.json"

// GitHub raw 在部分网络环境不可达时的备用 CDN 地址。
var defaultLibURLs = []string{
	defaultLibURL,
	"https://cdn.jsdelivr.net/gh/haonanren118/jiexiang-pansou-data@main/my_resources.json",
	"https://fastly.jsdelivr.net/gh/haonanren118/jiexiang-pansou-data@main/my_resources.json",
}

const (
	defaultLibPath = "/app/data/my_resources.json"
	remoteCacheTTL = 5 * time.Minute
	maxRemoteBytes = 8 << 20
)

// Resource 资源清单里的一条资源
type Resource struct {
	ID        string   `json:"id"`
	Title     string   `json:"title"`
	Aliases   []string `json:"aliases"`
	Content   string   `json:"content"`
	Tags      []string `json:"tags"`
	ShareURL  string   `json:"shareurl"`
	Password  string   `json:"password"`
	UpdatedAt string   `json:"updated_at"`
}

// libFile 资源清单文件结构，兼容 {"resources":[...]} 和 [...] 两种写法
type libFile struct {
	Resources []Resource `json:"resources"`
}

// JiexiangPlugin 「杰翔资源库」插件
type JiexiangPlugin struct {
	*plugin.BaseAsyncPlugin
}

func init() {
	plugin.RegisterGlobalPlugin(NewJiexiangPlugin())
}

// NewJiexiangPlugin 创建插件实例（优先级 1：自己的资源排在最前）
func NewJiexiangPlugin() *JiexiangPlugin {
	return &JiexiangPlugin{
		BaseAsyncPlugin: plugin.NewBaseAsyncPlugin(pluginName, 1),
	}
}

// Search 兼容性方法
func (p *JiexiangPlugin) Search(keyword string, ext map[string]interface{}) ([]model.SearchResult, error) {
	result, err := p.SearchWithResult(keyword, ext)
	if err != nil {
		return nil, err
	}
	return result.Results, nil
}

// SkipServiceFilter 插件内已按标题/别名/标签做过宽松匹配，跳过 Service 层原始标题硬过滤
func (p *JiexiangPlugin) SkipServiceFilter() bool { return true }

// SearchWithResult 执行搜索并返回包含 IsFinal 标记的结果
func (p *JiexiangPlugin) SearchWithResult(keyword string, ext map[string]interface{}) (model.PluginSearchResult, error) {
	return p.AsyncSearchWithResult(keyword, p.searchImpl, p.MainCacheKey, ext)
}

func parseResourceJSON(data []byte) ([]Resource, error) {
	trimmed := strings.TrimSpace(string(data))
	if trimmed == "" {
		return nil, nil
	}
	if strings.HasPrefix(trimmed, "[") {
		var arr []Resource
		if err := json.Unmarshal([]byte(trimmed), &arr); err != nil {
			return nil, err
		}
		return arr, nil
	}
	var lf libFile
	if err := json.Unmarshal([]byte(trimmed), &lf); err != nil {
		return nil, err
	}
	return lf.Resources, nil
}

func loadLocalResources(path string) ([]Resource, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	return parseResourceJSON(data)
}

type remoteEntry struct {
	mu        sync.Mutex
	resources []Resource
	fetchedAt time.Time
}

var (
	remoteMu      sync.Mutex
	remoteEntries = map[string]*remoteEntry{}
)

func getRemoteEntry(url string) *remoteEntry {
	remoteMu.Lock()
	defer remoteMu.Unlock()
	entry, ok := remoteEntries[url]
	if !ok {
		entry = &remoteEntry{}
		remoteEntries[url] = entry
	}
	return entry
}

func loadRemoteResources(client *http.Client, url string) ([]Resource, error) {
	entry := getRemoteEntry(url)
	entry.mu.Lock()
	defer entry.mu.Unlock()

	if !entry.fetchedAt.IsZero() && time.Since(entry.fetchedAt) < remoteCacheTTL {
		return entry.resources, nil
	}
	if client == nil {
		client = &http.Client{Timeout: 8 * time.Second}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, fmt.Errorf("[%s] 创建请求失败: %w", pluginName, err)
	}
	req.Header.Set("User-Agent", "Mozilla/5.0 (compatible; PanSou-Jiexiang/1.0)")
	req.Header.Set("Accept", "application/json, text/plain, */*")

	resp, err := client.Do(req)
	if err != nil {
		if len(entry.resources) > 0 {
			return entry.resources, nil // 网络失败时返回上次成功缓存
		}
		return nil, fmt.Errorf("[%s] 获取资源清单失败: %w", pluginName, err)
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		if len(entry.resources) > 0 {
			return entry.resources, nil
		}
		return nil, fmt.Errorf("[%s] 资源清单返回状态码: %d", pluginName, resp.StatusCode)
	}
	body, err := io.ReadAll(io.LimitReader(resp.Body, maxRemoteBytes+1))
	if err != nil {
		if len(entry.resources) > 0 {
			return entry.resources, nil
		}
		return nil, fmt.Errorf("[%s] 读取资源清单失败: %w", pluginName, err)
	}
	if len(body) > maxRemoteBytes {
		return nil, fmt.Errorf("[%s] 资源清单超过大小限制", pluginName)
	}
	resources, err := parseResourceJSON(body)
	if err != nil {
		if len(entry.resources) > 0 {
			return entry.resources, nil
		}
		return nil, fmt.Errorf("[%s] 解析资源清单失败: %w", pluginName, err)
	}
	entry.resources = resources
	entry.fetchedAt = time.Now()
	return resources, nil
}

// loadResources 优先使用显式配置，其次默认公开地址。
func loadResources(client *http.Client) ([]Resource, error) {
	if url := strings.TrimSpace(os.Getenv("JIEXIANG_LIB_URL")); url != "" {
		return loadRemoteResources(client, url)
	}
	if path := strings.TrimSpace(os.Getenv("JIEXIANG_LIB_PATH")); path != "" {
		return loadLocalResources(path)
	}
	if path := strings.TrimSpace(os.Getenv("MYLIB_PATH")); path != "" {
		return loadLocalResources(path)
	}
	if path := strings.TrimSpace(os.Getenv("JIEXIANG_LOCAL_FIRST")); path == "1" || path == "true" {
		if resources, err := loadLocalResources(defaultLibPath); err == nil {
			return resources, nil
		}
	}
	var lastErr error
	for _, url := range defaultLibURLs {
		resources, err := loadRemoteResources(client, url)
		if err == nil {
			return resources, nil
		}
		lastErr = err
	}
	return nil, lastErr
}

func parseDate(s string) time.Time {
	s = strings.TrimSpace(s)
	if s == "" {
		return time.Time{}
	}
	layouts := []string{
		"2006-01-02 15:04:05",
		"2006-01-02 15:04",
		"2006-01-02",
		"2006/01/02",
		time.RFC3339,
	}
	for _, l := range layouts {
		if t, err := time.ParseInLocation(l, s, time.Local); err == nil {
			return t
		}
	}
	return time.Time{}
}

// normalizeText 去掉空格、间隔号、标点等，只保留中文/字母/数字，便于匹配「哈利·波特」与「哈利波特」
func normalizeText(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(s) {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || unicode.Is(unicode.Han, r) {
			b.WriteRune(r)
		}
	}
	return b.String()
}

func (p *JiexiangPlugin) searchImpl(client *http.Client, keyword string, ext map[string]interface{}) ([]model.SearchResult, error) {
	kw := strings.ToLower(strings.TrimSpace(keyword))
	tokens := strings.Fields(kw)
	if len(tokens) == 0 {
		return []model.SearchResult{}, nil
	}
	kwNorm := normalizeText(kw)

	resources, err := loadResources(client)
	if err != nil {
		return nil, err
	}

	type scored struct {
		res   Resource
		score int
		dt    time.Time
	}

	var hits []scored
	for _, r := range resources {
		share := strings.TrimSpace(r.ShareURL)
		title := strings.TrimSpace(r.Title)
		if share == "" || title == "" {
			continue
		}
		// 只收夸克网盘链接（防止误填其他类型）
		if !strings.Contains(strings.ToLower(share), "pan.quark.cn") {
			continue
		}

		var hayParts []string
		hayParts = append(hayParts, title, r.Content)
		hayParts = append(hayParts, r.Aliases...)
		hayParts = append(hayParts, r.Tags...)
		hay := strings.ToLower(strings.Join(hayParts, " "))
		hayNorm := normalizeText(hay)

		matched := true
		for _, t := range tokens {
			nt := normalizeText(t)
			if !strings.Contains(hay, t) && (nt == "" || !strings.Contains(hayNorm, nt)) {
				matched = false
				break
			}
		}
		if !matched {
			continue
		}

		lt := strings.ToLower(title)
		ltNorm := normalizeText(title)
		score := 10 // 内容/别名/标签命中
		if lt == kw || (kwNorm != "" && ltNorm == kwNorm) {
			score = 100 // 标题完全一致
		} else if strings.HasPrefix(lt, kw) || (kwNorm != "" && strings.HasPrefix(ltNorm, kwNorm)) {
			score = 80 // 标题前缀
		} else if strings.Contains(lt, kw) || (kwNorm != "" && strings.Contains(ltNorm, kwNorm)) {
			score = 60 // 标题包含整个关键词
		}
		hits = append(hits, scored{res: r, score: score, dt: parseDate(r.UpdatedAt)})
	}

	// 排序：标题命中优先，其次更新时间新的在前
	sort.SliceStable(hits, func(i, j int) bool {
		if hits[i].score != hits[j].score {
			return hits[i].score > hits[j].score
		}
		return hits[i].dt.After(hits[j].dt)
	})

	results := make([]model.SearchResult, 0, len(hits))
	for _, h := range hits {
		r := h.res
		dt := h.dt
		if dt.IsZero() {
			dt = time.Now()
		}
		uid := strings.TrimSpace(r.ID)
		if uid == "" {
			uid = r.Title
		}
		content := strings.TrimSpace(r.Content)
		if content == "" {
			content = r.Title
		}
		results = append(results, model.SearchResult{
			UniqueID: fmt.Sprintf("%s-%s", pluginName, uid),
			Channel:  "",
			Datetime: dt,
			Title:    r.Title,
			Content:  content,
			Tags:     r.Tags,
			Links: []model.Link{
				{
					Type:      "quark",
					URL:       strings.TrimSpace(r.ShareURL),
					Password:  strings.TrimSpace(r.Password),
					Datetime:  dt,
					WorkTitle: r.Title,
				},
			},
		})
	}
	return results, nil
}
