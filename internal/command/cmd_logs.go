package command

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"golang.org/x/sync/errgroup"
)

func handleLogs(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.LogsS3 == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置日志对象存储（Logs S3）", "Logs S3 storage is not configured"))
	}
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	env, _ := splitArg(rest)
	if env == "" {
		return nil, usageErrorCtx(ctx,
			"/x logs <环境名>（可选 #all / #when:<日期>）", "/x logs prod",
			"/x logs <env> (optional #all / #when:<date>)", "/x logs prod",
		)
	}
	if !isValidLogsEnv(env) {
		return nil, model.ErrBadInput(i18n.Pick(ctx,
			"环境名仅支持字母、数字、点、横线和下划线（最长 64 字符）",
			"Environment name may only contain letters, digits, '.', '-', and '_' (max 64 chars)",
		))
	}

	now := d.now().UTC()
	if when, ok := inv.Tags.First("when"); ok {
		trimmedWhen := strings.TrimSpace(when)
		if trimmedWhen == "" {
			return nil, model.ErrBadInput(i18n.Pick(ctx,
				"#when 日期不能为空（支持 YYYY-MM-DD 或 RFC3339）",
				"#when date cannot be empty (use YYYY-MM-DD or RFC3339)",
			))
		}
		t, err := parseFlexibleTime(trimmedWhen)
		if err != nil {
			return nil, model.ErrBadInput(i18n.PickF(ctx,
				"无效的 #when 日期 %q（支持 YYYY-MM-DD 或 RFC3339）",
				"Invalid #when date %q (use YYYY-MM-DD or RFC3339)",
				trimmedWhen,
			))
		}
		now = t.UTC()
	}

	var todayObjs, yestObjs []store.ObjectInfo
	g, gCtx := errgroup.WithContext(ctx)
	g.Go(func() error {
		var err error
		todayObjs, err = d.LogsS3.List(gCtx, fmt.Sprintf("%s/logs/%s/", env, now.Format("2006-01-02")))
		return err
	})
	g.Go(func() error {
		var err error
		yestObjs, err = d.LogsS3.List(gCtx, fmt.Sprintf("%s/logs/%s/", env, now.AddDate(0, 0, -1).Format("2006-01-02")))
		return err
	})
	if err := g.Wait(); err != nil {
		return nil, err
	}

	allLogs := make([]store.ObjectInfo, 0, len(todayObjs)+len(yestObjs))
	for _, obj := range append(todayObjs, yestObjs...) {
		if !obj.LastModified.IsZero() {
			allLogs = append(allLogs, obj)
		}
	}
	if len(allLogs) == 0 {
		return nil, model.ErrMissing(i18n.PickF(ctx,
			"未找到环境 %s 近两日的对局日志",
			"No logs found for environment %s in the past 2 days",
			env,
		))
	}
	slices.SortFunc(allLogs, func(a, b store.ObjectInfo) int {
		return b.LastModified.Compare(a.LastModified)
	})
	const (
		defaultLogsLimit = 5
		maxAllLogs       = 50
	)
	limit := defaultLogsLimit
	if inv.Tags.Has("all") {
		limit = maxAllLogs
	}
	if len(allLogs) > limit {
		allLogs = allLogs[:limit]
	}

	keys := make([]string, len(allLogs))
	for i, obj := range allLogs {
		keys[i] = obj.Key
	}
	keysJSON, err := json.Marshal(keys)
	if err != nil {
		return nil, err
	}
	if err := d.KV.SetEX(ctx, store.LogsKey(groupScope(inv)), string(keysJSON), time.Hour); err != nil {
		return nil, err
	}

	results := make([]string, len(allLogs))
	g2, g2Ctx := errgroup.WithContext(ctx)
	g2.SetLimit(8)
	for i, obj := range allLogs {
		g2.Go(func() error {
			var doc struct {
				M struct {
					RoomID  int `json:"roomId"`
					Players []struct {
						Name string `json:"name"`
					} `json:"players"`
				} `json:"m"`
			}
			if err := d.LogsS3.GetJSON(g2Ctx, obj.Key, &doc); err != nil {
				return err
			}
			names := make([]string, len(doc.M.Players))
			for j, p := range doc.M.Players {
				names[j] = p.Name
			}
			results[i] = fmt.Sprintf(
				"%d. %d 👉 %s\n⏱️ %s (%.2f KiB)",
				i+1,
				doc.M.RoomID,
				strings.Join(names, " 🆚 "),
				obj.LastModified.In(shanghaiLoc).Format("2006-01-02 15:04:05"),
				float64(obj.Size)/1024,
			)
			return nil
		})
	}
	if err := g2.Wait(); err != nil {
		return nil, err
	}
	return textResp(strings.Join(results, "\n\n")), nil
}

func handleLog(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.LogsS3 == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置日志对象存储（Logs S3）", "Logs S3 storage is not configured"))
	}
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	rawIdx, _ := splitArg(rest)
	idx, err := strconv.Atoi(rawIdx)
	if err != nil {
		return nil, usageErrorCtx(ctx,
			"/x log <序号>（需先用 /x logs <环境名> 获取列表）", "/x log 1",
			"/x log <index> (run /x logs <env> first)", "/x log 1",
		)
	}
	raw, ok, err := d.KV.Get(ctx, store.LogsKey(groupScope(inv)))
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, model.ErrMissing(i18n.Pick(ctx, "当前没有缓存的日志列表，请先发 /x logs <环境名>", "No cached log list; run /x logs <env> first"))
	}
	var keys []string
	if err := json.Unmarshal([]byte(raw), &keys); err != nil {
		return nil, err
	}
	if idx < 1 || idx > len(keys) {
		return nil, model.ErrMissing(i18n.PickF(ctx,
			"日志序号 %d 超出范围（可选 1~%d）",
			"Log index %d out of range (1-%d)",
			idx, len(keys),
		))
	}
	presigned, err := d.LogsS3.PresignGet(ctx, keys[idx-1], time.Hour)
	if err != nil {
		return nil, err
	}
	return textResp(presigned), nil
}

func isValidLogsEnv(env string) bool {
	if env == "" || len(env) > 64 || env == "." || env == ".." {
		return false
	}
	for i := range len(env) {
		c := env[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '.' || c == '-' || c == '_' {
			continue
		}
		return false
	}
	return true
}

func parseFlexibleTime(s string) (time.Time, error) {
	for _, layout := range []string{time.RFC3339, "2006-01-02 15:04:05", "2006-01-02"} {
		if t, err := time.ParseInLocation(layout, s, time.UTC); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("unrecognized time: %s", s)
}
