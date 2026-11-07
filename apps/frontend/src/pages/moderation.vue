<template>
  <div class="normal-page">
    <div class="normal-page__sidebar">
      <aside class="universal-card">
        <h1>社区管理员</h1>
        <NavStack>
          <NavStackItem link="/moderation" label="信息统计">
            <ModrinthIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            link="/moderation/review"
            label="审核资源"
            :count="pendingCounts?.projects || 0"
          >
            <ModerationIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            link="/moderation/reports"
            label="举报"
            :count="pendingCounts?.reports || 0"
          >
            <ReportIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem link="/moderation/translations" label="翻译审核">
            <LanguagesIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            link="/moderation/appeals"
            label="封禁申诉"
            :count="pendingCounts?.appeals || 0"
          >
            <ShieldIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            link="/moderation/profile-reviews"
            label="资料审核"
            :count="pendingCounts?.profile_reviews || 0"
          >
            <UserIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            link="/moderation/image-reviews"
            label="图片审核"
            :count="pendingCounts?.image_reviews || 0"
          >
            <ImageIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem link="/moderation/translation-tracking" label="汉化监控">
            <CalendarClockIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/creators"
            label="高级创作者"
            :count="pendingCounts?.creator_applications || 0"
          >
            <StarIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/incentive-applications"
            label="激励申请"
            :count="pendingCounts?.incentive_applications || 0"
          >
            <CoinsIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/incentive-projects"
            label="激励项目"
          >
            <CoinsIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/payouts"
            label="提现处理"
            :count="pendingCounts?.payout_transfers || 0"
          >
            <CoinsIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/featured"
            label="推荐位"
          >
            <SparklesIcon aria-hidden="true" />
          </NavStackItem>
          <NavStackItem
            v-if="auth?.user?.role === 'admin'"
            link="/moderation/affiliates"
            label="联机合作方"
          >
            <HeartHandshakeIcon aria-hidden="true" />
          </NavStackItem>
        </NavStack>
      </aside>
    </div>
    <div class="normal-page__content">
      <NuxtPage />
    </div>
  </div>
</template>
<script setup>
import { onMounted, onUnmounted } from "vue";
import { SparklesIcon } from "@modrinth/assets";
import NavStack from "~/components/ui/NavStack.vue";
import NavStackItem from "~/components/ui/NavStackItem.vue";

import ModrinthIcon from "~/assets/images/utils/users.svg?component";
import ModerationIcon from "~/assets/images/sidebar/admin.svg?component";
import ReportIcon from "~/assets/images/utils/report.svg?component";
import LanguagesIcon from "~/assets/images/utils/languages.svg?component";
import ShieldIcon from "~/assets/images/utils/shield.svg?component";
import CalendarClockIcon from "~/assets/images/utils/calendar-clock.svg?component";
import StarIcon from "~/assets/images/utils/star.svg?component";
import CoinsIcon from "~/assets/images/utils/coins.svg?component";
import UserIcon from "~/assets/images/utils/user.svg?component";
import ImageIcon from "~/assets/images/utils/image.svg?component";
import HeartHandshakeIcon from "~/assets/images/utils/heart-handshake.svg?component";

const auth = await useAuth();

const { data: pendingCounts, refresh: refreshCounts } = await useAsyncData(
  "moderation-pending-counts",
  () => useBaseFetch("moderation/pending-counts", { internal: true }),
  { default: () => ({}) },
);

let refreshInterval;
onMounted(() => {
  refreshInterval = setInterval(() => {
    if (document.visibilityState === "visible") {
      refreshCounts();
    }
  }, 60000);
});
onUnmounted(() => {
  clearInterval(refreshInterval);
});

definePageMeta({
  middleware: "auth",
});
</script>
