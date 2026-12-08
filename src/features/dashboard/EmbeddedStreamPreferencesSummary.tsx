import { translate } from "../../lib/i18n";
import type { MoonlightHostLatencyPreferencesResponse } from "../../lib/types";

interface Props {
  preferences: MoonlightHostLatencyPreferencesResponse;
}

const codecLabels = { h264: "H.264", hevc: "HEVC (H.265)", av1: "AV1" };
const audioLabels = { stereo: "Stereo", surround51: "5.1", surround71: "7.1" };

export function EmbeddedStreamPreferencesSummary({ preferences }: Props) {
  const { video, audio } = preferences.effective;
  const overrides = preferences.overrides;
  const rows = [
    {
      label: "moonlight.shared.width",
      value: `${video.width} px`,
      override: overrides?.video?.width,
    },
    {
      label: "moonlight.shared.height",
      value: `${video.height} px`,
      override: overrides?.video?.height,
    },
    {
      label: "moonlight.shared.fps",
      value: `${video.fps} FPS`,
      override: overrides?.video?.fps,
    },
    {
      label: "moonlight.effective.bitrate",
      value: `${video.bitrateKbps} Kbps`,
      override: overrides?.video?.bitrateKbps,
    },
    {
      label: "moonlight.effective.codec",
      value: video.codecPreference.map((codec) => codecLabels[codec]).join(" → ")
        || translate("moonlight.effective.noCodec"),
      override: overrides?.video?.codecPreference,
    },
    {
      label: "moonlight.shared.embeddedDecoder",
      value: translate(`moonlight.effective.${video.decoderPreference}`),
      override: overrides?.video?.decoderPreference,
    },
    {
      label: "moonlight.shared.hdr",
      value: translate(video.hdr
        ? "moonlight.effective.enabled" : "moonlight.effective.disabled"),
      override: overrides?.video?.hdr,
    },
    {
      label: "moonlight.shared.chroma",
      value: translate(video.yuv444
        ? "moonlight.effective.enabled" : "moonlight.effective.disabled"),
      override: overrides?.video?.yuv444,
    },
    {
      label: "moonlight.effective.audio",
      value: audioLabels[audio.configuration],
      override: overrides?.audio?.configuration,
    },
    {
      label: "moonlight.effective.hostAudio",
      value: translate(audio.playOnHost
        ? "moonlight.effective.enabled" : "moonlight.effective.disabled"),
      override: overrides?.audio?.playOnHost,
    },
    {
      label: "moonlight.effective.targetBuffer",
      value: `${audio.targetBufferMs} ms`,
      override: overrides?.audio?.targetBufferMs,
    },
    {
      label: "moonlight.effective.maximumBuffer",
      value: `${audio.maximumBufferMs} ms`,
      override: overrides?.audio?.maximumBufferMs,
    },
  ];

  return (
    <section className="space-y-3 rounded border border-[#283252] bg-[#0d132b] p-3">
      <h3 className="text-sm font-medium text-[#d7e6f7]">
        {translate("moonlight.effective.title")}
      </h3>
      <p className="text-xs leading-5 text-[#8fa7c6]">
        {translate("moonlight.shared.summaryScope")}
      </p>
      <dl className="space-y-2 text-sm">
        {rows.map((row) => (
          <div key={row.label} className="flex flex-wrap justify-between gap-x-4 gap-y-1">
            <dt className="text-[#a8bed6]">{translate(row.label)}</dt>
            <dd className="text-right text-[#d7e6f7]">
              {row.value}
              <span className="ml-2 text-xs text-[#8fa7c6]">
                ({row.override != null
                  ? translate("moonlight.effective.host") : translate("moonlight.shared.default")})
              </span>
            </dd>
          </div>
        ))}
      </dl>
      <div className="space-y-2 text-xs leading-5 text-[#a8bed6]">
        <p>{translate("moonlight.effective.codecLimits")}</p>
        <p>{translate("moonlight.effective.decoderLimits")}</p>
        <p>{translate("moonlight.effective.audioLimits")}</p>
        <p>{translate("moonlight.shared.summaryOwnership")}</p>
      </div>
    </section>
  );
}
