package model

import (
	"testing"
	"time"

	jsonutil "pansou/util/json"
)

func TestSearchResponseDatetime(t *testing.T) {
	updated := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)
	for _, tc := range []struct {
		name string
		rows any
	}{
		{"MergedLink", []MergedLink{{}, {Datetime: updated}}},
		{"SearchResult", []SearchResult{{}, {Datetime: updated}}},
		{"Link", []Link{{}, {Datetime: updated}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			data, err := jsonutil.Marshal(tc.rows)
			if err != nil {
				t.Fatal(err)
			}
			var rows []map[string]any
			if err := jsonutil.Unmarshal(data, &rows); err != nil {
				t.Fatal(err)
			}
			if value, ok := rows[0]["datetime"]; ok {
				t.Errorf("未提供时间时应省略 datetime，实际为 %v", value)
			}
			if got := rows[1]["datetime"]; got != updated.Format(time.RFC3339) {
				t.Errorf("datetime = %v，期望 %q", got, updated.Format(time.RFC3339))
			}
		})
	}
}
