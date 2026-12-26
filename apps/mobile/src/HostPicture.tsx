import { useEffect, useState } from "react";
import { ActivityIndicator, Image, Text, View } from "react-native";
import type { Client } from "@socium/client";
import type { HostImage } from "@socium/client/protocol";
import { palette, styles } from "./styles";

/** The blob as a `data:` URL, which stays in memory: the phone's image cache would write a screenshot to disk. */
function dataUrl(blob: Blob) {
  return new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = () => reject(new Error("The picture could not be read."));
    reader.readAsDataURL(blob);
  });
}

/** A picture from the host, scaled down. Give it the file as its `key`, so another picture starts afresh. */
export function HostPicture({ client, image, label }: { client: Client; image: HostImage; label: string }) {
  const [uri, setUri] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const { file, width, height } = image;

  useEffect(() => {
    const controller = new AbortController();
    client.image(file, { small: true, signal: controller.signal }).then(dataUrl).then((loaded) => {
      if (!controller.signal.aborted) setUri(loaded);
    }, () => {
      if (!controller.signal.aborted) setFailed(true);
    });
    return () => controller.abort();
  }, [client, file]);

  if (failed) return <Text style={styles.muted}>This picture is not available.</Text>;
  return (
    <View style={[styles.picture, { aspectRatio: width / height }]}>
      {uri
        ? <Image accessible accessibilityLabel={label} source={{ uri }} style={styles.pictureImage} resizeMode="contain" />
        : <ActivityIndicator size="small" color={palette.mint} />}
    </View>
  );
}
