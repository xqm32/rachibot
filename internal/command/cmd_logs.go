package command

import (
	"context"
	"encoding/json"
	"fmt"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"golang.org/x/sync/errgroup"
)

var (
	logsEnvRe = regexp.MustCompile(`(?s)^logs\s+(\S+)`)
	logIdxRe  = regexp.MustCompile(`(?s)^log\s+(\d+)`)
)

func handleLogs(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	if d.LogsS3 == nil {
		return model.Response{}, model.ErrServiceUnavailable("logs s3 is not configured")
	}
	m := logsEnvRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return model.Response{}, model.ErrBadInput("invalid logs command")
	}
	env := m[1]

	now := d.now().UTC()
	if whenVals := inv.Labels["when"]; len(whenVals) > 0 && whenVals[0] != "" {
		if t, err := parseFlexibleTime(whenVals[0]); err == nil {
			now = t.UTC()
		}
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
		return model.Response{}, err
	}

	allLogs := make([]store.ObjectInfo, 0, len(todayObjs)+len(yestObjs))
	for _, obj := range append(todayObjs, yestObjs...) {
		if !obj.LastModified.IsZero() {
			allLogs = append(allLogs, obj)
		}
	}
	if len(allLogs) == 0 {
		return model.Response{}, model.ErrMissing(fmt.Sprintf("logs %s not found", env))
	}
	slices.SortFunc(allLogs, func(a, b store.ObjectInfo) int {
		return b.LastModified.Compare(a.LastModified)
	})
	if !inv.Tags.Has("all") && len(allLogs) > 5 {
		allLogs = allLogs[:5]
	}

	keys := make([]string, len(allLogs))
	for i, obj := range allLogs {
		keys[i] = obj.Key
	}
	keysJSON, err := json.Marshal(keys)
	if err != nil {
		return model.Response{}, err
	}
	if err := d.KV.SetEX(ctx, store.LogsKey(inv.Group), string(keysJSON), time.Hour); err != nil {
		return model.Response{}, err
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
		return model.Response{}, err
	}
	return textResp(strings.Join(results, "\n\n")), nil
}

func handleLog(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	if d.LogsS3 == nil {
		return model.Response{}, model.ErrServiceUnavailable("logs s3 is not configured")
	}
	m := logIdxRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return model.Response{}, model.ErrBadInput("invalid log command")
	}
	idx, err := strconv.Atoi(m[1])
	if err != nil {
		return model.Response{}, model.ErrBadInput("invalid log command")
	}
	raw, ok, err := d.KV.Get(ctx, store.LogsKey(inv.Group))
	if err != nil {
		return model.Response{}, err
	}
	if !ok {
		return model.Response{}, model.ErrMissing("logs not found")
	}
	var keys []string
	if err := json.Unmarshal([]byte(raw), &keys); err != nil {
		return model.Response{}, err
	}
	if idx < 1 || idx > len(keys) {
		return model.Response{}, model.ErrMissing(fmt.Sprintf("log %d not found", idx))
	}
	presigned, err := d.LogsS3.PresignGet(ctx, keys[idx-1], time.Hour)
	if err != nil {
		return model.Response{}, err
	}
	return textResp(presigned), nil
}

func parseFlexibleTime(s string) (time.Time, error) {
	for _, layout := range []string{time.RFC3339, "2006-01-02 15:04:05", "2006-01-02"} {
		if t, err := time.ParseInLocation(layout, s, time.UTC); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("unrecognized time: %s", s)
}
