import rego.v1

# This template is rendered by the exact numeric/CRC encoder. Direct records
# use framed raw strings; multi-record templates retain each correlated tuple.
# A frame stores the start and the end that names share once, and the complete
# text between them for each name.
# Frames and templates are raw text too: a candidate cuts out only the records of
# its own head or skeleton, and decodes nothing else in the bucket.
strict_direct_buckets := __STRICT_DIRECT__
strict_frames := __STRICT_FRAMES__
strict_template_routes := __STRICT_ROUTES__
tolerant_direct_buckets := __TOLERANT_DIRECT__
tolerant_frames := __TOLERANT_FRAMES__
tolerant_template_routes := __TOLERANT_ROUTES__
# Framed records share one newline between neighbours.
info_hash_buckets := __INFO_HASHES__
torrent_id_buckets := __TORRENT_IDS__
torrent_size_buckets := __TORRENT_SIZES__
batch_buckets := __BATCHES__
tracker_listing_buckets := __TRACKER_LISTINGS__

default selected_match := []

# A hash names exactly one torrent, so it decides before any name does.
selected_match := ["info_hash", score] if {
    anime_context
    score := framed_recommendation(info_hash_buckets[substring(known_info_hash, 0, 1)], known_info_hash)
} else := ["torrent_id", score] if {
    # So does the number a tracker gave the torrent.
    anime_context
    records := torrent_id_buckets[known_torrent.tracker][substring(known_torrent.id, count(known_torrent.id) - 1, 1)]
    score := framed_recommendation(records, known_torrent.id)
} else := ["torrent_size", score] if {
    anime_context
    lacks_torrent_identity
    score := torrent_size_recommendation(torrent_size_keys)
} else := ["strict", score] if {
    score := strict_recommendation
} else := [] if {
    strict_match("X")
} else := ["tolerant", score] if {
    score := tolerant_recommendation
} else := ["batch", score] if {
    anime_context
    lacks_torrent_identity
    release_group := input.release.release_group
    release_group != null
    key := batch_key(input.release.raw_title, release_group)
    score := framed_recommendation(batch_buckets[bucket_length(key)], key)
} else := ["tracker_listing", score] if {
    anime_context
    lacks_torrent_identity
    keys := tracker_listing_keys(input.release.raw_title)
    score := tracker_listing_recommendation(keys)
}

score_entry["seadex_info_hash_best"] := 400 if {
    selected_match == ["info_hash", 400]
}

score_entry["seadex_info_hash_listed"] := 200 if {
    selected_match == ["info_hash", 200]
}

score_entry["seadex_torrent_id_best"] := 400 if {
    selected_match == ["torrent_id", 400]
}

score_entry["seadex_torrent_id_listed"] := 200 if {
    selected_match == ["torrent_id", 200]
}

score_entry["seadex_torrent_size_best"] := 400 if {
    selected_match == ["torrent_size", 400]
}

score_entry["seadex_torrent_size_listed"] := 200 if {
    selected_match == ["torrent_size", 200]
}

score_entry["seadex_strict_best"] := 400 if {
    selected_match == ["strict", 400]
}

score_entry["seadex_strict_listed"] := 200 if {
    selected_match == ["strict", 200]
}

score_entry["seadex_tolerant_best"] := 400 if {
    selected_match == ["tolerant", 400]
}

score_entry["seadex_tolerant_listed"] := 200 if {
    selected_match == ["tolerant", 200]
}

score_entry["seadex_batch_best"] := 400 if {
    selected_match == ["batch", 400]
}

score_entry["seadex_batch_listed"] := 200 if {
    selected_match == ["batch", 200]
}

score_entry["seadex_tracker_listing_best"] := 400 if {
    selected_match == ["tracker_listing", 400]
}

score_entry["seadex_tracker_listing_listed"] := 200 if {
    selected_match == ["tracker_listing", 200]
}

# Hosts that predate the field have no such key and reject a direct reference to
# it, so it is read through its section. There it reads as "", which is neither a
# known hash nor a stated absence. Such a host passes the indexer's own value in
# `extra` instead, in whatever spelling the indexer used.
release_info_hash := object.get(input.release, "info_hash", "")

known_info_hash := release_info_hash if {
    is_string(release_info_hash)
    release_info_hash != ""
} else := legacy_info_hash if {
    release_info_hash == ""
    announced := object.get(object.get(input.release, "extra", {}), "info_hash", "")
    is_string(announced)
    legacy_info_hash := regex.replace(lower(trim_space(announced)), `^urn:btih:`, "")
    regex.match(`^[0-9a-f]{40}$`, legacy_info_hash)
}

lacks_info_hash if {
    release_info_hash == null
}

# A host without the field cannot state the absence. There, a release whose
# indexer announced no usable hash has none to go by either.
lacks_info_hash if {
    release_info_hash == ""
    not known_info_hash
}

# Older hosts lack these two fields as well, and read as "" here.
known_torrent := {"tracker": tracker, "id": id} if {
    tracker := object.get(input.release, "tracker", "")
    id := object.get(input.release, "tracker_torrent_id", "")
    is_string(tracker)
    is_string(id)
    regex.match(`^[0-9]+$`, id)
}

# The size and names of a whole release are weaker evidence. They are asked only
# when nothing says which torrent this is.
lacks_torrent_identity if {
    lacks_info_hash
    not known_torrent
}

# A torrent's exact size in bytes, with each group its title names. Two torrents
# of one group do not share a size by chance, and a size alone proves nothing.
torrent_size_keys := {key |
    object.get(input.release, "protocol", "") == "torrent"
    size := input.release.size_bytes
    is_number(size)
    size > 0
    some group_key in title_groups
    key := sprintf("%d|%s", [size, group_key])
}

# The group the host parsed counts only at an edge of the title. The others are
# the group in front and each one a property credits, such as "Softsubs (Group)".
title_groups contains group_key if {
    release_group := input.release.release_group
    release_group != null
    has_edge_group(input.release.raw_title, release_group)
    group_key := group_signature(release_group)
}

title_groups contains group_key if {
    pattern := `^\[([^\[\]]+)\]|\[[^\[\]()]*\(([^\[\]()]+)\)`
    some match in regex.find_all_string_submatch_n(pattern, trim_space(lower(input.release.raw_title)), -1)
    group_key := group_signature(concat("", [match[1], match[2]]))
    group_key != ""
}

torrent_size_recommendation(keys) := 400 if {
    some key in keys
    framed_recommendation(torrent_size_buckets[substring(key, 0, 2)], key) == 400
} else := 200 if {
    some key in keys
    framed_recommendation(torrent_size_buckets[substring(key, 0, 2)], key) == 200
}

framed_recommendation(records, key) := 400 if {
    contains(records, sprintf("\nB%s\n", [key]))
} else := 200 if {
    contains(records, sprintf("\nL%s\n", [key]))
}

# Keys, frame results and template results are rules, not functions, so a
# candidate computes each of them once for all score codes.
strict_key := key if {
    anime_context
    key := strict_signature(input.release.raw_title)
}

tolerant_key := key if {
    anime_context
    raw_title := input.release.raw_title
    release_group := input.release.release_group
    release_group != null
    group_key := group_signature(release_group)
    group_key != ""
    has_title_evidence(raw_title, release_group)
    ascii_tolerant_evidence(raw_title, release_group)
    has_edge_group(raw_title, release_group)
    key := sprintf("%s|%s", [group_key, tolerant_signature(raw_title, release_group)])
}

strict_frame_code := code if {
    code := frame_code(strict_frames, strict_key)
}

strict_template_code := code if {
    code := template_code(strict_template_routes, strict_key)
}

tolerant_frame_code := code if {
    code := frame_code(tolerant_frames, tolerant_key)
}

tolerant_template_code := code if {
    code := template_code(tolerant_template_routes, tolerant_key)
}

strict_recommendation := 400 if {
    strict_match("B")
} else := 200 if {
    strict_match("L")
}

tolerant_recommendation := 400 if {
    tolerant_match("B")
} else := 200 if {
    tolerant_match("L")
}

strict_match(code) if {
    direct_match(strict_direct_buckets, strict_key, code)
}

strict_match(code) if {
    strict_frame_code == code
}

strict_match(code) if {
    strict_template_code == code
}

tolerant_match(code) if {
    direct_match(tolerant_direct_buckets, tolerant_key, code)
}

tolerant_match(code) if {
    tolerant_frame_code == code
}

tolerant_match(code) if {
    tolerant_template_code == code
}

bucket_length(key) := length if {
    length := sprintf("%d", [count(key)])
}

blob_key(key) := encoded if {
    percent := replace(key, "%", "%25")
    tick := replace(percent, "`", "%60")
    newline := replace(tick, "\n", "%0A")
    encoded := replace(newline, "\r", "%0D")
}

direct_match(buckets, key, code) if {
    blob := buckets[bucket_length(key)]
    contains(blob, sprintf("\n%s%s\n", [code, blob_key(key)]))
}

# A route's records alternate a header, which is a score code and the text its
# names share, with the framed list of what is particular to each name.
route_fields(buckets, route) := fields if {
    parts := split(buckets[bucket_length(route)], sprintf("\t\n\t=%s\t", [blob_key(route)]))
    records := split(parts[1], "\t\n\t=")
    fields := split(records[0], "\t")
}

# In order of preference. One pattern with these as its alternatives reports the
# wrong end of the match on hosts built with regex 1.13.1.
frame_head_patterns := ["^.*?s[0-9]+e", "^.*? - ", "^.*?[^0-9][0-9]"]

# The head comes from the key itself. The suffix is taken from what follows the
# head, so the two never overlap, and the rest must be one complete line.
frame_code(frames, key) := code if {
    heads := [found |
        some pattern in frame_head_patterns
        found := regex.find_n(pattern, key, 1)[0]
    ]
    head := heads[0]
    fields := route_fields(frames, head)
    tail := blob_key(trim_prefix(key, head))
    some index, header in fields
    index % 2 == 0
    code := substring(header, 0, 1)
    suffix := trim_prefix(header, code)
    endswith(tail, suffix)
    contains(fields[index + 1], sprintf("\n%s\n", [trim_suffix(tail, suffix)]))
}

template_escaped(key) := escaped if {
    markers := replace(key, "¦", "¦¦")
    escaped := replace(markers, "§", "¦§")
}

template_code(routes, key) := code if {
    escaped := template_escaped(key)
    captures := regex.find_n("[0-9a-f]{8}|[0-9]+", escaped, -1)
    skeleton := regex.replace(escaped, "[0-9a-f]{8}|[0-9]+", "§")
    fields := route_fields(routes, skeleton)
    some index, header in fields
    index % 2 == 0
    code := substring(header, 0, 1)
    constants := split(trim_prefix(header, code), ",")
    constants_match(captures, constants)
    tuple := variable_tuple(captures, constants)
    contains(fields[index + 1], sprintf(" %s ", [tuple]))
}

constants_match(captures, constants) if {
    count(captures) == count(constants)
    not constant_mismatch(captures, constants)
}

constant_mismatch(captures, constants) if {
    some index
    constants[index] != ""
    captures[index] != constants[index]
}

variable_tuple(captures, constants) := tuple if {
    values := [capture |
        some index
        capture := captures[index]
        constants[index] == ""
    ]
    tuple := concat(",", values)
}

anime_context if {
    input.context.is_anime == true
}

release_basename(raw_title) := basename if {
    normalized_path := replace(raw_title, "\\", "/")
    parts := split(normalized_path, "/")
    basename := parts[count(parts) - 1]
}

release_stem(raw_title) := stem if {
    lowercase_basename := lower(release_basename(raw_title))
    stem := regex.replace(lowercase_basename, "\\.(avi|m2ts|mkv|mp4|ts|webm)$", "")
}

strict_signature(raw_title) := signature if {
    normalized_whitespace := regex.replace(release_stem(raw_title), "[\\t\\r\\n ]+", " ")
    signature := regex.replace(normalized_whitespace, "^[\\t\\r\\n ]+|[\\t\\r\\n ]+$", "")
}

group_signature(value) := signature if {
    signature := regex.replace(lower(value), "[^a-z0-9]+", "")
}

strip_edge_group(value, release_group) := remainder if {
    trimmed := trim_space(value)
    group_signature(release_group) != ""
    startswith(trimmed, "[")
    pieces := split(trimmed, "]")
    count(pieces) > 1
    group_signature(pieces[0]) == group_signature(release_group)
    remainder := trim_space(concat("]", array.slice(pieces, 1, count(pieces))))
} else := remainder if {
    trimmed := trim_space(value)
    prefix := sprintf("%s -", [trim_space(lower(release_group))])
    startswith(trimmed, prefix)
    remainder := trim_space(trim_prefix(trimmed, prefix))
} else := remainder if {
    trimmed := trim_space(value)
    suffix := sprintf(" - %s", [trim_space(lower(release_group))])
    endswith(trimmed, suffix)
    remainder := trim_space(trim_suffix(trimmed, suffix))
} else := remainder if {
    trimmed := trim_space(value)
    suffix := sprintf("-%s", [trim_space(lower(release_group))])
    endswith(trimmed, suffix)
    remainder := trim_space(trim_suffix(trimmed, suffix))
} else := remainder if {
    trimmed := trim_space(value)
    suffix := sprintf("[%s]", [trim_space(lower(release_group))])
    endswith(trimmed, suffix)
    remainder := trim_space(trim_suffix(trimmed, suffix))
} else := remainder if {
    remainder := trim_space(value)
}

has_edge_group(raw_title, release_group) if {
    stem := trim_space(release_stem(raw_title))
    group_signature(release_group) != ""
    strip_edge_group(stem, release_group) != stem
}

tolerant_signature(raw_title, release_group) := signature if {
    stem := release_stem(raw_title)
    without_group := strip_edge_group(stem, release_group)
    without_crc := regex.replace(without_group, "\\[[ \\t\\r\\n]*[0-9a-f]{8}[ \\t\\r\\n]*\\]", "")
    normalized := regex.replace(without_crc, "[^a-z0-9]+", " ")
    signature := trim_space(normalized)
}

ascii_tolerant_evidence(raw_title, release_group) if {
    regex.match("^[\\x00-\\x7f]*$", release_stem(raw_title))
    regex.match("^[\\x00-\\x7f]*$", release_group)
}

technical_tokens := {
    "aac", "atmos", "av1", "bd", "bdrip", "bluray", "ddp", "dts", "flac",
    "h264", "h265", "hevc", "opus", "remux", "truehd", "web", "webdl", "webrip",
    "x264", "x265",
}

title_token(token) if {
    token != ""
    not regex.match("^[0-9]+$", token)
    not regex.match("^(v[0-9]+|s[0-9]+e[0-9]+|e[0-9]+)$", token)
    not regex.match("^[0-9]{3,4}p$", token)
    not technical_tokens[token]
}

has_title_evidence(raw_title, release_group) if {
    stem := strip_edge_group(release_stem(raw_title), release_group)
    without_crc := regex.replace(stem, "\\[[ \\t\\r\\n]*[0-9a-f]{8}[ \\t\\r\\n]*\\]", "")
    normalized := regex.replace(without_crc, "[^a-z0-9]+", " ")
    some token in split(normalized, " ")
    title_token(token)
}

# The whole title is used here: a slash in a batch title belongs to the show's
# name, and a batch title is never a path.
batch_key(raw_title, release_group) := key if {
    regex.match("^[\\x00-\\x7f]*$", raw_title)
    regex.match("^[\\x00-\\x7f]*$", release_group)
    group_key := group_signature(release_group)
    group_key != ""
    title := trim_space(lower(raw_title))
    without_group := strip_edge_group(title, release_group)
    without_group != title
    without_crc := regex.replace(without_group, "\\[[ \\t\\r\\n]*[0-9a-f]{8}[ \\t\\r\\n]*\\]", "")
    parts := batch_parts(without_crc)
    key := concat("|", [group_key, regex.replace(parts[0], "[^a-z0-9]+", ""), parts[1], technical_key(parts[2])])
}

batch_parts(title) := [match[1], concat("", ["s", match[2]]), match[3]] if {
    matches := regex.find_all_string_submatch_n("^(.*?)(?:^|[^a-z0-9])(?:s|season[ ._]?)0*([0-9]{1,2})((?:[^a-z0-9].*)?)$", title, 1)
    match := matches[0]
} else := [match[1], concat("-", [match[2], match[3]]), match[4]] if {
    matches := regex.find_all_string_submatch_n("^(.*?)(?:^|[^a-z0-9])0*([0-9]{1,4}) ?[-~] ?0*([0-9]{1,4})((?:[^a-z0-9].*)?)$", title, 1)
    match := matches[0]
}

batch_filler_tokens := {"batch", "complete"}

technical_key(value) := key if {
    tokens := {token |
        some token in split(regex.replace(value, "[^a-z0-9]+", " "), " ")
        token != ""
        not batch_filler_tokens[token]
    }
    key := concat(" ", sort(tokens))
}

# A title an indexer builds from tracker properties names its group twice: in
# front and in a property such as "Softsubs (Group)". Both are read from the
# title, so the match does not depend on which one the host takes.
tracker_listing_keys(raw_title) := keys if {
    regex.match("^[\\x00-\\x7f]*$", raw_title)
    matches := regex.find_all_string_submatch_n(`^\[([^\[\]]+)\]([^\[\]]*[^a-z0-9\[\]])(?:s|season[ ._]?)0*([0-9]{1,2}) *((?:\[[^\[\]]+\])+)$`, trim_space(lower(raw_title)), 1)
    listing := matches[0]
    group_key := group_signature(listing[1])
    group_key != ""
    listing_credits_group(listing[4], group_key)
    season := listing[3]
    show := listing_show(listing[2])
    show[1] in {"", season}
    title := regex.replace(show[0], "[^a-z0-9]+", "")
    regex.match("[a-z]", title)
    tokens := listing_tokens(regex.replace(listing[4], `\([^()]*\)`, " "))
    source := single_fact({fact | some token in tokens; fact := listing_sources[token]})
    resolution := single_fact({fact | some token in tokens; fact := listing_resolution(token)})
    codec := single_fact({fact | some token in tokens; fact := listing_codecs[token]})
    remux := listing_remux(tokens)
    # A stored key holds only the facts its file names state, so each fact is
    # looked up kept and left out. Source and resolution are never both left out.
    keys := {key |
        some kept in [[source, resolution], [source, ""], ["", resolution]]
        concat("", kept) != ""
        some kept_codec in [codec, ""]
        key := concat("|", [group_key, title, concat("", ["s", season]), kept[0], kept[1], kept_codec, remux])
    }
}

tracker_listing_recommendation(keys) := 400 if {
    some key in keys
    framed_recommendation(tracker_listing_buckets[bucket_length(key)], key) == 400
} else := 200 if {
    some key in keys
    framed_recommendation(tracker_listing_buckets[bucket_length(key)], key) == 200
}

listing_credits_group(properties, group_key) if {
    some credit in regex.find_all_string_submatch_n(`\[(?:softsubs|hardsubs|raw|translated)[^\[\]()]*\(([^\[\]()]*)\)`, properties, -1)
    group_signature(credit[1]) == group_key
}

# The show's name without a season at its end, and that season.
listing_show(name) := [match[1], match[2]] if {
    matches := regex.find_all_string_submatch_n(`^(.*[^a-z0-9])(?:s|season[ ._]?)0*([0-9]{1,2})[^a-z0-9]*$`, name, 1)
    match := matches[0]
} else := [match[1], match[2]] if {
    matches := regex.find_all_string_submatch_n(`^(.*[^a-z0-9])0*([0-9]{1,2})(?:st|nd|rd|th)[ ._]season[^a-z0-9]*$`, name, 1)
    match := matches[0]
} else := [name, ""]

listing_tokens(value) := tokens if {
    padded := sprintf(" %s ", [trim_space(regex.replace(value, "[^a-z0-9]+", " "))])
    bluray := replace(padded, " blu ray ", " bluray ")
    webdl := replace(bluray, " web dl ", " webdl ")
    webrip := replace(webdl, " web rip ", " webrip ")
    h264 := replace(webrip, " h 264 ", " h264 ")
    h265 := replace(h264, " h 265 ", " h265 ")
    tokens := {token | some token in split(h265, " "); token != ""}
}

# Two different values contradict each other, so there is no key.
single_fact(values) := "" if {
    count(values) == 0
} else := value if {
    count(values) == 1
    some value in values
}

listing_remux(tokens) := "remux" if {
    some token in ["remux", "bdremux"]
    token in tokens
} else := ""

listing_resolution(token) := token if {
    regex.match(`^[0-9]{3,4}[pi]$`, token)
} else := "2160p" if {
    token == "4k"
} else := resolution if {
    matches := regex.find_all_string_submatch_n(`^([0-9]{3,4})x([0-9]{3,4})$`, token, 1)
    frame := matches[0]
    resolution := object.get(listing_frame_widths, frame[1], sprintf("%sp", [frame[2]]))
}

# "disc" is stated beside the disc's own source, so a disc image never matches.
listing_sources := {
    "bd": "bd", "bdremux": "bd", "bdrip": "bd", "bluray": "bd", "brrip": "bd", "remux": "bd",
    "web": "web", "webdl": "web", "webrip": "web",
    "dvd": "dvd", "dvdrip": "dvd",
    "hdtv": "tv", "tv": "tv",
    "iso": "disc", "m2ts": "disc", "vob": "disc"
}

listing_codecs := {
    "av1": "av1",
    "avc": "h264", "h264": "h264", "x264": "h264",
    "h265": "h265", "hevc": "h265", "x265": "h265"
}

listing_frame_widths := {"1280": "720p", "1920": "1080p", "3840": "2160p"}
