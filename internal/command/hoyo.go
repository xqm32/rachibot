package command

import (
	"cmp"
	"fmt"
	"html"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

type hoyoGameID string

const (
	hoyoGenshin hoyoGameID = "ys"
	hoyoHSR     hoyoGameID = "sr"
	hoyoZZZ     hoyoGameID = "zzz"
	hoyoHYG     hoyoGameID = "hyg"
	hoyoBH3     hoyoGameID = "bh3"
)

type hoyoCategory string

const (
	hoyoCatAll     hoyoCategory = ""
	hoyoCatBP      hoyoCategory = "bp"
	hoyoCatBanner  hoyoCategory = "banner"
	hoyoCatVersion hoyoCategory = "version"
	hoyoCatEvent   hoyoCategory = "event"
)

type hoyoQuery struct {
	Games      []hoyoGameID
	Category   hoyoCategory
	MaxDays    int
	IncludeAll bool
}

type hoyoEvent struct {
	Game      hoyoGameID   `json:"game"`
	AnnID     int          `json:"ann_id"`
	Title     string       `json:"title"`
	Category  hoyoCategory `json:"category"`
	StartTime time.Time    `json:"start_time"`
	EndTime   time.Time    `json:"end_time"`
}

type hoyoAnnResponse struct {
	Retcode int    `json:"retcode"`
	Message string `json:"message"`
	Data    struct {
		List    []hoyoAnnGroup    `json:"list"`
		PicList []hoyoPicAnnGroup `json:"pic_list"`
	} `json:"data"`
}

type hoyoAnnGroup struct {
	TypeID    int           `json:"type_id"`
	TypeLabel string        `json:"type_label"`
	List      []hoyoAnnItem `json:"list"`
}

type hoyoPicAnnGroup struct {
	TypeID   int            `json:"type_id"`
	TypeList []hoyoAnnGroup `json:"type_list"`
}

type hoyoAnnItem struct {
	AnnID     int    `json:"ann_id"`
	Title     string `json:"title"`
	Subtitle  string `json:"subtitle"`
	StartTime string `json:"start_time"`
	EndTime   string `json:"end_time"`
	TagLabel  string `json:"tag_label"`
}

var defaultHoyoGames = []hoyoGameID{hoyoGenshin, hoyoHSR, hoyoZZZ, hoyoHYG, hoyoBH3}

var hoyoGameAliases = map[string]hoyoGameID{
	"ys":      hoyoGenshin,
	"genshin": hoyoGenshin,
	"gi":      hoyoGenshin,
	"原神":      hoyoGenshin,

	"sr":       hoyoHSR,
	"hsr":      hoyoHSR,
	"starrail": hoyoHSR,
	"星铁":       hoyoHSR,
	"崩铁":       hoyoHSR,
	"星穹铁道":     hoyoHSR,

	"zzz": hoyoZZZ,
	"jql": hoyoZZZ,
	"绝区零": hoyoZZZ,

	"hyg":         hoyoHYG,
	"xbgd":        hoyoHYG,
	"pp":          hoyoHYG,
	"petitplanet": hoyoHYG,
	"星布谷地":        hoyoHYG,
	"星布":          hoyoHYG,
	"谷地":          hoyoHYG,

	"bh3": hoyoBH3,
	"hi3": hoyoBH3,
	"崩3":  hoyoBH3,
	"崩坏3": hoyoBH3,
}

var hoyoCategoryAliases = map[string]hoyoCategory{
	"bp":      hoyoCatBP,
	"月卡":      hoyoCatBP,
	"大月卡":     hoyoCatBP,
	"纪行":      hoyoCatBP,
	"勋礼":      hoyoCatBP,
	"城募":      hoyoCatBP,
	"凭证":      hoyoCatBP,
	"banner":  hoyoCatBanner,
	"pool":    hoyoCatBanner,
	"卡池":      hoyoCatBanner,
	"池":       hoyoCatBanner,
	"抽卡":      hoyoCatBanner,
	"祈愿":      hoyoCatBanner,
	"跃迁":      hoyoCatBanner,
	"补给":      hoyoCatBanner,
	"ver":     hoyoCatVersion,
	"version": hoyoCatVersion,
	"版本":      hoyoCatVersion,
	"event":   hoyoCatEvent,
	"活动":      hoyoCatEvent,
}

var hoyoBPKeywords = []string{"纪行", "无名勋礼", "丽都城募", "作战凭证", "络米足迹", "旅行季卡", "奇物相遇卡"}

var hoyoBannerKeywords = []string{"祈愿", "跃迁", "频段", "补给", "调频", "奇域秘藏", "卓越搭档"}

var hoyoVersionKeywords = []string{"版本更新说明", "版本更新公告", "更新公告", "全新内容一览"}

var hoyoNoiseKeywords = []string{
	"防沉迷",
	"公平运营",
	"隐私保护",
	"谨防诈骗",
	"封号名单",
	"问题修复",
	"已知问题",
	"游戏优化",
	"游戏调研",
	"有奖问卷",
	"客服",
	"社媒",
	"社区一览",
	"官方社媒",
	"FAQ",
	"周边",
	"企业微信",
	"战绩工具",
	"战绩更新",
	"羁绊命名",
	"处理方案",
	"声明",
	"资源更新通知",
	"内容展示页",
	"小程序",
	"每日签到",
	"商城",
	"外挂",
	"违规行为",
	"常见问题答疑",
	"社区友好公约",
	"内容创作指引",
	"设备推荐清单",
}

func hoyoUsageError(loc i18n.Locale) error {
	return usageErrorLocale(loc,
		i18n.ByLocale(loc, "/x hoyo [游戏] [分类] [天数]", "/x hoyo [game] [category] [days]"),
		i18n.ByLocale(loc, "/x hoyo bp · /x hoyo 原神 卡池 · /x hoyo sr zzz 7d", "/x hoyo bp · /x hoyo ys banner · /x hoyo sr zzz 7d"),
		i18n.ByLocale(loc,
			"游戏：ys/原神、sr/星铁、zzz/绝区零、hyg/星布谷地、bh3/崩坏3（默认全选）",
			"Games: ys (Genshin), sr (Star Rail), zzz, hyg (Petit Planet), bh3 (default all)",
		),
		i18n.ByLocale(loc,
			"分类：bp/大月卡、banner/卡池、ver/版本、event/活动（加 /x#all 可看常驻公告）",
			"Category: bp, banner, ver, event (add /x#all for permanent notices)",
		),
	)
}

func parseHoyoQuery(rest string, inv dsl.Invocation) (hoyoQuery, error) {
	return parseHoyoQueryLocale(i18n.Zh, rest, inv)
}

func parseHoyoQueryLocale(loc i18n.Locale, rest string, inv dsl.Invocation) (hoyoQuery, error) {
	q := hoyoQuery{
		IncludeAll: inv.Tags.Has("all"),
	}
	if inv.Tags.Has("bp") {
		q.Category = hoyoCatBP
	} else if inv.Tags.Has("banner") {
		q.Category = hoyoCatBanner
	}
	if rawDays, ok := inv.Tags.First("days"); ok {
		days, err := strconv.Atoi(strings.TrimSpace(rawDays))
		if err != nil || days < 1 || days > 365 {
			return hoyoQuery{}, hoyoUsageError(loc)
		}
		q.MaxDays = days
	}

	seenGames := make(map[hoyoGameID]bool, len(defaultHoyoGames))
	for tok := range strings.FieldsSeq(rest) {
		low := strings.ToLower(strings.TrimSpace(tok))
		if low == "" {
			continue
		}
		if g, ok := hoyoGameAliases[low]; ok {
			if !seenGames[g] {
				seenGames[g] = true
				q.Games = append(q.Games, g)
			}
			continue
		}
		if cat, ok := hoyoCategoryAliases[low]; ok {
			q.Category = cat
			continue
		}
		if days, ok := parseHoyoDayToken(low); ok {
			q.MaxDays = days
			continue
		}
		return hoyoQuery{}, hoyoUsageError(loc)
	}

	if len(q.Games) == 0 {
		q.Games = slices.Clone(defaultHoyoGames)
	}
	return q, nil
}

func parseHoyoDayToken(tok string) (int, bool) {
	var rawNum string
	switch {
	case strings.HasSuffix(tok, "d"):
		rawNum = strings.TrimSuffix(tok, "d")
	case strings.HasSuffix(tok, "天"):
		rawNum = strings.TrimSuffix(tok, "天")
	default:
		return 0, false
	}
	if rawNum == "" {
		return 0, false
	}
	n, err := strconv.Atoi(rawNum)
	if err != nil || n < 1 || n > 365 {
		return 0, false
	}
	return n, true
}

func cleanHoyoText(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return ""
	}
	if strings.ContainsRune(s, '<') {
		if extracted, err := dsl.ExtractText(strings.NewReader(s)); err == nil {
			s = extracted
		}
	}
	s = html.UnescapeString(s)
	fields := strings.Fields(s)
	return strings.Join(fields, " ")
}

func extractHoyoEvents(game hoyoGameID, resp hoyoAnnResponse, now time.Time, includeAll bool) []hoyoEvent {
	var rawItems []hoyoAnnItem
	for _, grp := range resp.Data.List {
		rawItems = append(rawItems, grp.List...)
	}
	for _, pic := range resp.Data.PicList {
		for _, sub := range pic.TypeList {
			rawItems = append(rawItems, sub.List...)
		}
	}

	seenAnnID := make(map[int]bool, len(rawItems))
	seenFallback := make(map[string]bool, len(rawItems))
	events := make([]hoyoEvent, 0, len(rawItems))

	for _, item := range rawItems {
		title := cleanHoyoText(item.Title)
		if title == "" {
			continue
		}
		subtitle := cleanHoyoText(item.Subtitle)
		tagLabel := cleanHoyoText(item.TagLabel)

		endTime, err := time.ParseInLocation("2006-01-02 15:04:05", strings.TrimSpace(item.EndTime), shanghaiLoc)
		if err != nil || !endTime.After(now) {
			continue
		}
		startTime, err := time.ParseInLocation("2006-01-02 15:04:05", strings.TrimSpace(item.StartTime), shanghaiLoc)
		if err != nil {
			startTime = now
		}

		if item.AnnID > 0 {
			if seenAnnID[item.AnnID] {
				continue
			}
			seenAnnID[item.AnnID] = true
		} else {
			key := title + "|" + item.EndTime
			if seenFallback[key] {
				continue
			}
			seenFallback[key] = true
		}

		cat := classifyHoyoEvent(title, subtitle, tagLabel)
		if !includeAll {
			if endTime.Sub(now) > 120*24*time.Hour || endTime.Sub(startTime) > 180*24*time.Hour {
				continue
			}
			if cat == hoyoCatEvent && isHoyoNoiseTitle(title) {
				continue
			}
		}

		events = append(events, hoyoEvent{
			Game:      game,
			AnnID:     item.AnnID,
			Title:     title,
			Category:  cat,
			StartTime: startTime,
			EndTime:   endTime,
		})
	}

	slices.SortFunc(events, func(a, b hoyoEvent) int {
		ma, mb := a.nextMilestone(now), b.nextMilestone(now)
		if !ma.Equal(mb) {
			return ma.Compare(mb)
		}
		if pa, pb := hoyoCatPriority(a.Category), hoyoCatPriority(b.Category); pa != pb {
			return cmp.Compare(pa, pb)
		}
		return cmp.Compare(a.Title, b.Title)
	})
	return events
}

func (e hoyoEvent) nextMilestone(now time.Time) time.Time {
	if e.StartTime.After(now) {
		return e.StartTime
	}
	return e.EndTime
}

func classifyHoyoEvent(title, subtitle, tagLabel string) hoyoCategory {
	combined := title + " " + subtitle
	for _, kw := range hoyoBPKeywords {
		if strings.Contains(combined, kw) {
			return hoyoCatBP
		}
	}
	if tagLabel == "扭蛋" || tagLabel == "卡池公告" {
		return hoyoCatBanner
	}
	for _, kw := range hoyoBannerKeywords {
		if strings.Contains(title, kw) {
			return hoyoCatBanner
		}
	}
	for _, kw := range hoyoVersionKeywords {
		if strings.Contains(title, kw) {
			return hoyoCatVersion
		}
	}
	return hoyoCatEvent
}

func isHoyoNoiseTitle(title string) bool {
	for _, kw := range hoyoNoiseKeywords {
		if strings.Contains(title, kw) {
			return true
		}
	}
	return false
}

func hoyoCatPriority(cat hoyoCategory) int {
	switch cat {
	case hoyoCatBP:
		return 0
	case hoyoCatVersion:
		return 1
	case hoyoCatBanner:
		return 2
	default:
		return 3
	}
}

func hoyoCatIcon(cat hoyoCategory) string {
	switch cat {
	case hoyoCatBP:
		return "🎫"
	case hoyoCatVersion:
		return "📦"
	case hoyoCatBanner:
		return "🎲"
	default:
		return "🎉"
	}
}

func filterHoyoEvents(events []hoyoEvent, q hoyoQuery, now time.Time) []hoyoEvent {
	if q.Category == hoyoCatAll && q.MaxDays <= 0 {
		return events
	}
	maxDur := time.Duration(q.MaxDays) * 24 * time.Hour
	out := make([]hoyoEvent, 0, len(events))
	for _, ev := range events {
		if q.Category != hoyoCatAll && ev.Category != q.Category {
			continue
		}
		if q.MaxDays > 0 && ev.nextMilestone(now).Sub(now) > maxDur {
			continue
		}
		out = append(out, ev)
	}
	return out
}

func formatHoyoCountdownLocale(loc i18n.Locale, ev hoyoEvent, now time.Time) string {
	if ev.StartTime.After(now) {
		return fmt.Sprintf(
			i18n.ByLocale(loc, "🔜 %s后开始 · %s开始", "🔜 Starts in %s · %s"),
			formatCompactDurationLocale(loc, ev.StartTime.Sub(now)),
			ev.StartTime.In(shanghaiLoc).Format("01-02 15:04"),
		)
	}
	rem := ev.EndTime.Sub(now)
	badge := "🟢"
	switch {
	case rem <= 3*24*time.Hour:
		badge = "🔴"
	case rem <= 7*24*time.Hour:
		badge = "🟡"
	}
	return fmt.Sprintf(
		i18n.ByLocale(loc, "%s 剩%s · %s截止", "%s %s left · ends %s"),
		badge,
		formatCompactDurationLocale(loc, rem),
		ev.EndTime.In(shanghaiLoc).Format("01-02 15:04"),
	)
}

func formatCompactDurationLocale(loc i18n.Locale, d time.Duration) string {
	if d < time.Minute {
		return i18n.ByLocale(loc, "<1分", "<1m")
	}
	totalMin := int(d / time.Minute)
	days := totalMin / (24 * 60)
	hours := (totalMin % (24 * 60)) / 60
	mins := totalMin % 60
	switch {
	case days > 7:
		return fmt.Sprintf(i18n.ByLocale(loc, "%d天", "%dd"), days)
	case days > 0:
		if hours > 0 {
			return fmt.Sprintf(i18n.ByLocale(loc, "%d天%d小时", "%dd%dh"), days, hours)
		}
		return fmt.Sprintf(i18n.ByLocale(loc, "%d天", "%dd"), days)
	case hours > 0:
		if mins > 0 {
			return fmt.Sprintf(i18n.ByLocale(loc, "%d小时%d分", "%dh%dm"), hours, mins)
		}
		return fmt.Sprintf(i18n.ByLocale(loc, "%d小时", "%dh"), hours)
	default:
		return fmt.Sprintf(i18n.ByLocale(loc, "%d分", "%dm"), mins)
	}
}

func selectOverviewEvents(events []hoyoEvent, limit int) []hoyoEvent {
	if len(events) <= limit {
		return events
	}
	keep := make([]bool, len(events))
	count := 0
	for i, ev := range events {
		if ev.Category == hoyoCatBP || ev.Category == hoyoCatVersion {
			keep[i] = true
			count++
			if count >= limit {
				break
			}
		}
	}
	for i := range events {
		if count >= limit {
			break
		}
		if !keep[i] {
			keep[i] = true
			count++
		}
	}
	out := make([]hoyoEvent, 0, count)
	for i, ev := range events {
		if keep[i] {
			out = append(out, ev)
		}
	}
	return out
}

func formatHoyoCalendarLocale(loc i18n.Locale, byGame map[hoyoGameID][]hoyoEvent, q hoyoQuery, now time.Time, failed []hoyoGameID) string {
	localNow := now.In(shanghaiLoc)
	var b strings.Builder
	fmt.Fprintf(&b, i18n.ByLocale(loc, "📅 米哈游游戏日历 (%s)", "📅 HoYoverse Calendar (%s)"), localNow.Format("01-02 15:04"))

	isOverview := len(q.Games) > 1 && q.Category == hoyoCatAll && !q.IncludeAll
	perGameLimit := 25
	if isOverview {
		perGameLimit = 6
	}

	specMap := make(map[hoyoGameID]mhyGameSpec, len(mhyGameSpecs))
	for _, sp := range mhyGameSpecs {
		specMap[sp.ID] = sp
	}

	failedSet := make(map[hoyoGameID]bool, len(failed))
	for _, f := range failed {
		failedSet[f] = true
	}

	for _, gid := range q.Games {
		sp := specMap[gid]
		gameName := i18n.ByLocale(loc, sp.Name, sp.NameEn)
		events := byGame[gid]
		fmt.Fprintf(&b, "\n\n%s 【%s】", sp.Emoji, gameName)
		if failedSet[gid] {
			b.WriteString(i18n.ByLocale(loc, "\n  ⚠️ 公告拉取失败", "\n  ⚠️ Failed to fetch announcements"))
			continue
		}
		if len(events) == 0 {
			b.WriteString(i18n.ByLocale(loc, "\n  暂无符合条件的近期日程", "\n  No matching upcoming events"))
			continue
		}

		shown := events
		if isOverview {
			shown = selectOverviewEvents(events, perGameLimit)
		} else if len(shown) > perGameLimit {
			shown = shown[:perGameLimit]
		}

		for _, ev := range shown {
			title := model.TruncateRunes(ev.Title, 44)
			fmt.Fprintf(&b, "\n%s %s\n   %s", hoyoCatIcon(ev.Category), title, formatHoyoCountdownLocale(loc, ev, now))
		}
		if len(events) > len(shown) {
			fmt.Fprintf(&b, i18n.ByLocale(loc,
				"\n   ... 另有 %d 项（可发 /x#all hoyo 或 /x hoyo <游戏> 查看）",
				"\n   ... and %d more (use /x#all hoyo or /x hoyo <game>)",
			), len(events)-len(shown))
		}
	}

	return b.String()
}
