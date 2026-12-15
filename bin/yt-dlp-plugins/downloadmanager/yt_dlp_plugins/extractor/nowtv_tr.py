# Download Manager's own yt-dlp extractor for NOW TV (nowtv.com.tr).
# Loaded by the official yt-dlp.exe from bin\yt-dlp-plugins\, so it survives `yt-dlp -U`.
#
# An episode page names its video id in the player code; POST /ajax/stream with that id
# returns an unprotected HLS playlist (bound to the client's IP, valid for a while).

from yt_dlp.extractor.common import InfoExtractor
from yt_dlp.utils import ExtractorError, clean_html, int_or_none, urlencode_postdata


class NowTvTrIE(InfoExtractor):
    IE_NAME = 'nowtv.com.tr'
    _VALID_URL = r'https?://(?:www\.)?nowtv\.com\.tr/(?P<id>[^/?#]+/(?:izle|(?:bolum|fragman)/[^/?#]+))/?(?:[?#]|$)'

    def _real_extract(self, url):
        page_id = self._match_id(url)
        webpage = self._download_webpage(url, page_id)
        video_id = self._search_regex(
            r'''ajax/stream['"]\s*,\s*\{\s*video_id\s*:\s*(\d+)''', webpage, 'video id')
        video = self._search_json(r'\bvideo\s*:', webpage, 'video info', video_id, default={})
        program = self._search_json(r'\bprogram\s*:', webpage, 'program info', video_id, default={})

        stream = self._download_json(
            'https://www.nowtv.com.tr/ajax/stream', video_id, 'Downloading stream address',
            data=urlencode_postdata({'video_id': video_id}),
            headers={'X-Requested-With': 'XMLHttpRequest', 'Referer': url})
        if stream.get('code') != 200 or not stream.get('video_url'):
            raise ExtractorError('NOW TV did not return a stream for this video', expected=True)

        series = clean_html(program.get('name'))
        name = clean_html(video.get('name'))
        episode = int_or_none(self._search_regex(r'/bolum/(\d+)', url, 'episode', default=None))
        return {
            'id': video_id,
            'title': ' - '.join(filter(None, [series, name])) or self._og_search_title(webpage),
            'series': series,
            'season_number': int_or_none(video.get('season')),
            'episode_number': episode,
            'thumbnail': self._og_search_thumbnail(webpage, default=None),
            'formats': self._extract_m3u8_formats(stream['video_url'], video_id, 'mp4', m3u8_id='hls'),
            'http_headers': {'Referer': 'https://www.nowtv.com.tr/'},
        }
