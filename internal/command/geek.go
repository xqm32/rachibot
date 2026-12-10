package command

import (
	"crypto/sha256"
	"crypto/sha512"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"hash/crc32"
	"math/big"
	"net/netip"
	"strconv"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

// ---------- CIDR / Subnet Calculator ----------

func formatCIDRInfoLocale(loc i18n.Locale, raw string) (string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", usageErrorLocale(loc,
			i18n.ByLocale(loc, "/x cidr <IP/前缀长度>", "/x cidr <IP/prefix>"),
			"/x cidr 192.168.1.0/24",
		)
	}
	pfx, err := netip.ParsePrefix(trimmed)
	if err != nil {
		return "", model.WrapDomainError(model.ErrInvalidInput, i18n.ByLocale(loc,
			"CIDR 网段格式无效，请检查 IP 与掩码长度\n示例：/x cidr 192.168.1.0/24",
			"Invalid CIDR prefix; check IP and mask length\nExample: /x cidr 192.168.1.0/24",
		), err)
	}
	netPfx := pfx.Masked()
	bits := netPfx.Bits()

	if netPfx.Addr().Is4() {
		a4 := netPfx.Addr().As4()
		netInt := binary.BigEndian.Uint32(a4[:])
		var mask uint32
		if bits > 0 {
			mask = ^uint32(0) << (32 - bits)
		}
		wildcard := ^mask
		bcastInt := netInt | wildcard
		total := uint64(1) << (32 - bits)

		var usable uint64
		var firstHost, lastHost string
		switch bits {
		case 32:
			usable = 1
			firstHost = formatUint32IPv4(netInt)
			lastHost = firstHost
		case 31:
			usable = 2
			firstHost = formatUint32IPv4(netInt)
			lastHost = formatUint32IPv4(bcastInt)
		default:
			usable = total - 2
			firstHost = formatUint32IPv4(netInt + 1)
			lastHost = formatUint32IPv4(bcastInt - 1)
		}

		return strings.Join([]string{
			fmt.Sprintf("🌐 CIDR: %s", netPfx.String()),
			fmt.Sprintf("🎭 Netmask: %s (Wildcard: %s)", formatUint32IPv4(mask), formatUint32IPv4(wildcard)),
			fmt.Sprintf("📡 Network: %s | Broadcast: %s", formatUint32IPv4(netInt), formatUint32IPv4(bcastInt)),
			fmt.Sprintf("🖥️ Range: %s - %s", firstHost, lastHost),
			fmt.Sprintf("🔢 Hosts: %d total (%d usable)", total, usable),
		}, "\n"), nil
	}

	// IPv6
	a16 := netPfx.Addr().As16()
	startInt := new(big.Int).SetBytes(a16[:])
	hostBits := uint(128 - bits) //nolint:gosec // bits is in [0, 128] for valid IPv6 prefix
	total := new(big.Int).Lsh(big.NewInt(1), hostBits)
	endInt := new(big.Int).Add(startInt, new(big.Int).Sub(total, big.NewInt(1)))
	var endBytes [16]byte
	endInt.FillBytes(endBytes[:])
	endAddr := netip.AddrFrom16(endBytes)

	return strings.Join([]string{
		fmt.Sprintf("🌐 CIDR (IPv6): %s", netPfx.String()),
		fmt.Sprintf("📡 Start: %s", netPfx.Addr().String()),
		fmt.Sprintf("🏁 End: %s", endAddr.String()),
		fmt.Sprintf("🔢 Addresses: %s", total.String()),
	}, "\n"), nil
}

func formatUint32IPv4(v uint32) string {
	var b [4]byte
	binary.BigEndian.PutUint32(b[:], v)
	return netip.AddrFrom4(b).String()
}

// ---------- 5-Field Cron Parser & Next-5 Schedule ----------

type cronField struct {
	bits uint64
	wild bool
}

func (f cronField) matches(val int) bool {
	return f.bits&(uint64(1)<<val) != 0
}

type cronSpec struct {
	raw    string
	minute cronField
	hour   cronField
	dom    cronField
	month  cronField
	dow    cronField
}

var cronMacros = map[string]string{
	"@hourly":   "0 * * * *",
	"@daily":    "0 0 * * *",
	"@midnight": "0 0 * * *",
	"@weekly":   "0 0 * * 0",
	"@monthly":  "0 0 1 * *",
	"@yearly":   "0 0 1 1 *",
	"@annually": "0 0 1 1 *",
}

var cronMonthNames = map[string]int{
	"jan": 1, "feb": 2, "mar": 3, "apr": 4, "may": 5, "jun": 6,
	"jul": 7, "aug": 8, "sep": 9, "oct": 10, "nov": 11, "dec": 12,
}

var cronDOWNames = map[string]int{
	"sun": 0, "mon": 1, "tue": 2, "wed": 3, "thu": 4, "fri": 5, "sat": 6,
}

func parseCronField(loc i18n.Locale, field string, minVal, maxVal int, names map[string]int, wrapSevenToZero bool) (cronField, error) {
	if field == "*" {
		var mask uint64
		for i := minVal; i <= maxVal; i++ {
			mask |= uint64(1) << i
		}
		return cronField{bits: mask, wild: true}, nil
	}

	var mask uint64
	for part := range strings.SplitSeq(field, ",") {
		part = strings.TrimSpace(part)
		if part == "" {
			return cronField{}, model.ErrBadInput(i18n.ByLocaleF(loc,
				"Cron 字段 %q 存在空片段",
				"empty cron segment in %q",
				field,
			))
		}
		rangeStr, stepStr, hasStep := strings.Cut(part, "/")
		step := 1
		if hasStep {
			n, err := strconv.Atoi(stepStr)
			if err != nil || n <= 0 {
				return cronField{}, model.ErrBadInput(i18n.ByLocaleF(loc,
					"Cron 步长无效：%q",
					"invalid cron step %q",
					stepStr,
				))
			}
			step = n
		}

		lo, hi := minVal, maxVal
		switch {
		case rangeStr == "*":
		case strings.Contains(rangeStr, "-"):
			aStr, bStr, _ := strings.Cut(rangeStr, "-")
			a, err := parseCronAtom(loc, aStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			b, err := parseCronAtom(loc, bStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			if a > b {
				return cronField{}, model.ErrBadInput(i18n.ByLocaleF(loc,
					"Cron 范围无效：%q",
					"invalid cron range %q",
					rangeStr,
				))
			}
			lo, hi = a, b
		default:
			v, err := parseCronAtom(loc, rangeStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			lo = v
			if hasStep {
				hi = maxVal
			} else {
				hi = v
			}
		}

		for v := lo; v <= hi; v += step {
			bitVal := v
			if wrapSevenToZero && bitVal == 7 {
				bitVal = 0
			}
			mask |= uint64(1) << bitVal
		}
	}
	if mask == 0 {
		return cronField{}, model.ErrBadInput(i18n.ByLocaleF(loc,
			"Cron 字段 %q 未匹配任何有效值",
			"empty cron schedule for %q",
			field,
		))
	}
	return cronField{bits: mask, wild: false}, nil
}

func parseCronAtom(loc i18n.Locale, raw string, minVal, maxVal int, names map[string]int, allowSeven bool) (int, error) {
	if names != nil {
		if v, ok := names[strings.ToLower(raw)]; ok {
			return v, nil
		}
	}
	n, err := strconv.Atoi(raw)
	if err != nil {
		return 0, model.ErrBadInput(i18n.ByLocaleF(loc,
			"Cron 标记无效：%q",
			"invalid cron token %q",
			raw,
		))
	}
	upper := maxVal
	if allowSeven && upper < 7 {
		upper = 7
	}
	if n < minVal || n > upper {
		return 0, model.ErrBadInput(i18n.ByLocaleF(loc,
			"Cron 数值 %d 超出范围 [%d, %d]",
			"cron value %d out of range [%d, %d]",
			n, minVal, upper,
		))
	}
	return n, nil
}

func parseCronSpecLocale(loc i18n.Locale, expr string) (cronSpec, error) {
	trimmed := strings.TrimSpace(expr)
	if macro, ok := cronMacros[strings.ToLower(trimmed)]; ok {
		trimmed = macro
	}
	fields := strings.Fields(trimmed)
	if len(fields) != 5 {
		return cronSpec{}, usageErrorLocale(loc,
			i18n.ByLocale(loc, "/x cron <分 时 日 月 周>", "/x cron <min hour dom month dow>"),
			"/x cron */5 * * * *",
		)
	}
	minute, err := parseCronField(loc, fields[0], 0, 59, nil, false)
	if err != nil {
		return cronSpec{}, err
	}
	hour, err := parseCronField(loc, fields[1], 0, 23, nil, false)
	if err != nil {
		return cronSpec{}, err
	}
	dom, err := parseCronField(loc, fields[2], 1, 31, nil, false)
	if err != nil {
		return cronSpec{}, err
	}
	month, err := parseCronField(loc, fields[3], 1, 12, cronMonthNames, false)
	if err != nil {
		return cronSpec{}, err
	}
	dow, err := parseCronField(loc, fields[4], 0, 6, cronDOWNames, true)
	if err != nil {
		return cronSpec{}, err
	}
	return cronSpec{
		raw:    trimmed,
		minute: minute,
		hour:   hour,
		dom:    dom,
		month:  month,
		dow:    dow,
	}, nil
}

func (s cronSpec) dayMatches(t time.Time) bool {
	domMatch := s.dom.matches(t.Day())
	dowMatch := s.dow.matches(int(t.Weekday()))
	if !s.dom.wild && !s.dow.wild {
		return domMatch || dowMatch
	}
	return domMatch && dowMatch
}

func (s cronSpec) nextRuns(from time.Time, count int) []time.Time {
	cur := from.In(shanghaiLoc).Truncate(time.Minute).Add(time.Minute)
	limit := cur.AddDate(4, 0, 0)
	out := make([]time.Time, 0, count)

	for cur.Before(limit) && len(out) < count {
		if !s.month.matches(int(cur.Month())) {
			cur = time.Date(cur.Year(), cur.Month()+1, 1, 0, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.dayMatches(cur) {
			cur = time.Date(cur.Year(), cur.Month(), cur.Day()+1, 0, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.hour.matches(cur.Hour()) {
			cur = time.Date(cur.Year(), cur.Month(), cur.Day(), cur.Hour()+1, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.minute.matches(cur.Minute()) {
			cur = cur.Add(time.Minute)
			continue
		}
		out = append(out, cur)
		cur = cur.Add(time.Minute)
	}
	return out
}

func formatCronScheduleLocale(loc i18n.Locale, expr string, now time.Time) (string, error) {
	spec, err := parseCronSpecLocale(loc, expr)
	if err != nil {
		return "", err
	}
	runs := spec.nextRuns(now, 5)
	if len(runs) == 0 {
		return "", model.ErrBadInput(i18n.ByLocale(loc,
			"该 Cron 表达式在未来 4 年内没有匹配的触发时间",
			"No matching cron triggers within the next 4 years",
		))
	}
	fields := strings.Fields(spec.raw)
	lines := []string{
		fmt.Sprintf("⏰ Cron: %s", spec.raw),
		fmt.Sprintf(i18n.ByLocale(loc,
			"📋 分(%s) 时(%s) 日(%s) 月(%s) 周(%s)",
			"📋 min(%s) hour(%s) dom(%s) month(%s) dow(%s)",
		), fields[0], fields[1], fields[2], fields[3], fields[4]),
		i18n.ByLocale(loc, "📅 接下来 5 次触发 (Asia/Shanghai):", "📅 Next 5 runs (Asia/Shanghai):"),
	}
	for i, r := range runs {
		lines = append(lines, fmt.Sprintf("%d. %s (%s)", i+1, r.Format("2006-01-02 15:04"), r.Weekday().String()[:3]))
	}
	return strings.Join(lines, "\n"), nil
}

// ---------- Encoding, Hash & UUID Helpers ----------

func encodeBase64(text string) string {
	return base64.StdEncoding.EncodeToString([]byte(text))
}

func decodeBase64FlexibleLocale(loc i18n.Locale, raw string) (string, error) {
	cleaned := strings.TrimSpace(raw)
	if cleaned == "" {
		return "", usageErrorLocale(loc,
			i18n.ByLocale(loc, "/x b64d <Base64字符串>", "/x b64d <Base64 string>"),
			"/x b64d aGVsbG8=",
		)
	}
	for _, enc := range []*base64.Encoding{
		base64.StdEncoding,
		base64.RawStdEncoding,
		base64.URLEncoding,
		base64.RawURLEncoding,
	} {
		if b, err := enc.DecodeString(cleaned); err == nil {
			return string(b), nil
		}
	}
	return "", model.ErrBadInput(i18n.ByLocale(loc, "无效的 Base64 编码内容", "Invalid Base64 input"))
}

func computeHashLocale(loc i18n.Locale, algo, text string) (string, error) {
	switch strings.ToLower(strings.TrimSpace(algo)) {
	case "", "sha256":
		sum := sha256.Sum256([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "sha384":
		sum := sha512.Sum384([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "sha512":
		sum := sha512.Sum512([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "crc32":
		return fmt.Sprintf("%08x", crc32.ChecksumIEEE([]byte(text))), nil
	default:
		return "", model.ErrBadInput(i18n.ByLocale(loc,
			"不支持的摘要算法（仅支持 sha256、sha384、sha512、crc32）",
			"Unsupported hash algorithm (supported: sha256, sha384, sha512, crc32)",
		))
	}
}

func generateUUIDsLocale(loc i18n.Locale, arg string) (string, error) {
	version := "v7"
	count := 1
	for field := range strings.FieldsSeq(arg) {
		switch strings.ToLower(field) {
		case "v4", "4":
			version = "v4"
		case "v7", "7":
			version = "v7"
		default:
			n, err := strconv.Atoi(field)
			if err != nil || n < 1 || n > 10 {
				return "", usageErrorLocale(loc,
					i18n.ByLocale(loc, "/x uuid [v4|v7] [数量 1~10]", "/x uuid [v4|v7] [count 1..10]"),
					"/x uuid v7 3",
				)
			}
			count = n
		}
	}
	out := make([]string, count)
	for i := range count {
		var (
			id  uuid.UUID
			err error
		)
		if version == "v4" {
			id, err = uuid.NewRandom()
		} else {
			id, err = uuid.NewV7()
		}
		if err != nil {
			return "", err
		}
		out[i] = id.String()
	}
	return strings.Join(out, "\n"), nil
}
